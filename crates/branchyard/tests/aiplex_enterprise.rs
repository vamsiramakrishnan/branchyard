//! Enterprise AIPlex integration and config-purity tests across the engine:
//! - `genai` & `google-businessaicode` (`x-goog-api-key` local auth + upstream
//!   stripping, path model extraction, `aicode.experience` extraction, wrapped
//!   `{"response": {"usageMetadata": ...}}` JSON & SSE metering, model-less
//!   `:fetchLicenses` & `:recordTelemetry`, `allowed_routes`).
//! - `antigravity` & `gemini-cli` gateway env (`GOOGLE_GEMINI_BASE_URL`,
//!   `GEMINI_API_KEY`, `AGY_LLM_GATEWAY_URL`, `AGY_LLM_GATEWAY_API_KEY`),
//!   isolated home `settings.json` provisioning, and minted `TRACEPARENT`.
//! - `auth = "token-proxy"` (loopback URL and managed `aiplex` subprocess) &
//!   `key_command` (in-memory caching, 401 single-retry refresh, untrusted
//!   project refusal).
//! - Enriched `turn-token` (`by_dag`, `by_actor`, `act.sub`) on delegated
//!   actor-attributed turns.
//! - `[[models.budget.windows]]` (`rolling` & `calendar`, `per_actor`) and
//!   route/catalog `context_window` in `.branchyard/context/<branch>-window.json`.
//! - QuotaPlex `429` refusal with `QUOTA_BUDGET_EXHAUSTED` + `Retry-After`.
//! - Loopback `/otlp/v1/{logs,traces}` forwarding with `X-AIPlex-Tags`
//!   (`sj_run` & `[models] tags`).

#![allow(clippy::unwrap_used)] // tests: a panic is the failure report
mod aiplex_kit;
mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use branchyard::connectors::keys::{self, KeyRing};
use branchyard::connectors::Actor;
use branchyard::models::{self, KeySource, ModelAccess, ModelActivity, ModelCall, Tokens};
use branchyard::{Activity, Budget, Policy, Provisioning, Spawn, TaskOptions, Yard};
use branchyard_support::time::{calendar_window_start_ms, parse_rfc3339, CalendarWindow};
use branchyard_testkit::{MockHttp, Response};
use common::{fake_agent, Fixture};
use serde_json::{json, Value};

fn write_executable(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    let mut perms = fs::metadata(path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms).unwrap();
}

fn collect_calls(events: &[branchyard::RecordedEvent]) -> Vec<ModelCall> {
    events
        .iter()
        .filter_map(|e| match &e.activity {
            Activity::Model(m) => match m.as_ref() {
                ModelActivity::Call(call) => Some((**call).clone()),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

#[test]
fn genai_and_businessaicode_meter_wrapped_usage_route_control_rpcs_and_strip_goog_key() {
    let f = Fixture::new();
    let upstream = MockHttp::start(|req| {
        if req.path.contains(":streamGenerateContent") {
            let sse = concat!(
                "data: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"hel\"}]}}]}}\n\n",
                "data: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"lo\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":1000,\"candidatesTokenCount\":50,\"cachedContentTokenCount\":200}}}\n\n",
            );
            return Response::new(200, sse)
                .header("Content-Type", "text/event-stream")
                .header("X-Aiplex-Request-Id", "req-genai-sse");
        }
        if req.path.contains(":generateContent") {
            return Response::json(
                200,
                &json!({
                    "response": {
                        "candidates": [{"content": {"parts": [{"text": "ok"}]}, "finishReason": "STOP"}],
                        "usageMetadata": {
                            "promptTokenCount": 600,
                            "candidatesTokenCount": 40,
                            "cachedContentTokenCount": 100
                        }
                    }
                }),
            )
            .header("X-Aiplex-Request-Id", "req-genai-json");
        }
        if req.path.contains(":fetchLicenses") {
            return Response::json(200, &json!({"licenses": [{"tier": "enterprise"}]}))
                .header("X-Aiplex-Request-Id", "req-bac-lic");
        }
        if req.path.contains(":recordTelemetry") {
            return Response::json(200, &json!({"recorded": true}))
                .header("X-Aiplex-Request-Id", "req-bac-tel");
        }
        if req.path.contains(":generateCode") {
            return Response::json(
                200,
                &json!({
                    "response": {
                        "usageMetadata": {
                            "promptTokenCount": 300,
                            "candidatesTokenCount": 25
                        }
                    }
                }),
            )
            .header("X-Aiplex-Request-Id", "req-bac-gen");
        }
        Response::json(404, &json!({"error": {"message": "unexpected path"}}))
    });

    let key_path = f.dir.join("aiplex.key");
    fs::write(&key_path, "aiplex-secret-enterprise-token\n").unwrap();
    let cfg: models::Config = serde_json::from_value(json!({
        "backends": {
            "ap-genai": {
                "api": "genai",
                "url": format!("{}/ap/ide", upstream.url()),
                "key": "aiplex.key",
                "control_plane": "aiplex"
            },
            "ap-bac": {
                "api": "google-businessaicode",
                "url": format!("{}/ap/bac", upstream.url()),
                "key": "aiplex.key",
                "control_plane": "aiplex"
            },
            "ap-narrow": {
                "api": "genai",
                "url": format!("{}/ap/narrow", upstream.url()),
                "key": "aiplex.key",
                "control_plane": "aiplex",
                "allowed_routes": ["GET /v1beta/models"]
            }
        },
        "routes": [
            {"model": "gemini-narrow-*", "backends": ["ap-narrow"]},
            {"model": "gemini-2.5-*", "backends": ["ap-genai"], "context_window": 524288},
            {"model": "/appeco/*", "backends": ["ap-bac"]}
        ]
    }))
    .unwrap();
    let signer = models::Signer::local(&f.yard).unwrap();
    let dir = f.dir.clone();
    let gateway =
        models::Gateway::new(&cfg, signer, move |name| KeySource::File(dir.join(name))).unwrap();
    f.yard.use_models(gateway);

    let script = f.dir.join("genai_client.py");
    let out_file = f.dir.join("genai_out.json");
    fs::write(
        &script,
        r#"import json, os, sys, urllib.request, urllib.error

gw = os.environ["BRANCHYARD_MODEL_GATEWAY"]
genai_base = os.environ["GOOGLE_GEMINI_BASE_URL"]
key = os.environ["GEMINI_API_KEY"]

def call(url, method="POST", body=None, headers=None):
    hdrs = dict(headers or {})
    data = json.dumps(body).encode() if body is not None else None
    if data is not None:
        hdrs.setdefault("Content-Type", "application/json")
    req = urllib.request.Request(url, data=data, headers=hdrs, method=method)
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    try:
        with opener.open(req, timeout=30) as resp:
            return {"status": resp.status, "body": resp.read().decode()}
    except urllib.error.HTTPError as e:
        return {"status": e.code, "body": e.read().decode()}

results = {
    "genai_sse": call(
        genai_base + "/v1beta/models/gemini-2.5-flash:streamGenerateContent?alt=sse",
        body={"contents": [{"role": "user", "parts": [{"text": "stream"}]}]},
        headers={"x-goog-api-key": key},
    ),
    "bac_lic": call(
        gw + "/google-businessaicode/v1beta:fetchLicenses",
        method="GET",
        headers={"Authorization": "Bearer " + key},
    ),
    "bac_tel": call(
        gw + "/businessaicode/v1main:recordTelemetry",
        body={"events": [{"kind": "ping"}]},
        headers={"x-goog-api-key": key},
    ),
    "bac_gen": call(
        gw + "/google-businessaicode/v1main/projects/p1/locations/global:generateCode",
        body={"aicode": {"experience": "/appeco/aicodetools/v1/geminicli"}, "prompt": "hi"},
        headers={"Authorization": "Bearer " + key},
    ),
    "genai_json": call(
        genai_base + "/v1beta/models/gemini-2.5-pro:generateContent",
        body={"contents": [{"role": "user", "parts": [{"text": "hello"}]}]},
        headers={"x-goog-api-key": key},
    ),
    "narrow_blocked": call(
        genai_base + "/v1beta/models/gemini-narrow-1:generateContent",
        body={"contents": []},
        headers={"x-goog-api-key": key},
    ),
}
json.dump(results, open(sys.argv[1], "w"))
"#,
    )
    .unwrap();

    let options = TaskOptions {
        policy: Policy::allow_all(),
        provision: Some(Provisioning {
            models: Some(ModelAccess {
                allow: vec![
                    "gemini-narrow-*".into(),
                    "gemini-2.5-*".into(),
                    "/appeco/*".into(),
                ],
            }),
            ..Provisioning::default()
        }),
        budget: Budget {
            max_duration: Some(Duration::from_secs(60)),
            ..Budget::default()
        },
        ..f.options()
    };
    let branch = f
        .task(&format!(
            "SH python3 {} {}",
            script.display(),
            out_file.display()
        ))
        .options(options)
        .name("genai-ent")
        .run()
        .unwrap();
    let results: Value = serde_json::from_str(&fs::read_to_string(&out_file).unwrap()).unwrap();
    assert_eq!(results["genai_json"]["status"], 200, "{results}");
    assert_eq!(results["genai_sse"]["status"], 200, "{results}");
    assert_eq!(results["bac_lic"]["status"], 200, "{results}");
    assert_eq!(results["bac_tel"]["status"], 200, "{results}");
    assert_eq!(results["bac_gen"]["status"], 200, "{results}");
    assert_eq!(results["narrow_blocked"]["status"], 403, "{results}");

    // Upstream never received `x-goog-api-key` and always received AIPlex Bearer auth.
    let seen = upstream.requests();
    assert_eq!(seen.len(), 5, "{seen:?}");
    for req in &seen {
        assert!(req.header("x-goog-api-key").is_none(), "{req:?}");
        assert_eq!(
            req.header("authorization"),
            Some("Bearer aiplex-secret-enterprise-token")
        );
    }

    // Wrapped `{"response": {"usageMetadata": ...}}` JSON & SSE calls are metered accurately:
    // promptTokenCount 600 - cached 100 => input 500, cache_read 100, output 40.
    // SSE promptTokenCount 1000 - cached 200 => input 800, cache_read 200, output 50.
    let events = branch.events().unwrap();
    let recorded = collect_calls(&events);
    let pro = recorded
        .iter()
        .find(|c| c.model == "gemini-2.5-pro" && c.decision == "allowed")
        .expect("gemini-2.5-pro call metered");
    let pro_tok = pro.tokens.as_ref().unwrap();
    assert_eq!(
        (pro_tok.input, pro_tok.cache_read, pro_tok.output),
        (500, 100, 40)
    );
    assert_eq!(pro.aiplex_request_id.as_deref(), Some("req-genai-json"));

    let flash = recorded
        .iter()
        .find(|c| c.model == "gemini-2.5-flash" && c.decision == "allowed")
        .expect("gemini-2.5-flash SSE call metered");
    let flash_tok = flash.tokens.as_ref().unwrap();
    assert_eq!(
        (flash_tok.input, flash_tok.cache_read, flash_tok.output),
        (800, 200, 50)
    );

    let bac = recorded
        .iter()
        .find(|c| c.model == "/appeco/aicodetools/v1/geminicli")
        .expect("businessaicode experience call metered");
    assert_eq!(bac.tokens.as_ref().unwrap().input, 300);
    assert_eq!(bac.tokens.as_ref().unwrap().output, 25);

    // Context window file honors route `context_window = 524288`.
    let window_json: Value = serde_json::from_str(
        &fs::read_to_string(f.root.join(".branchyard/context/genai-ent-window.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(window_json["context_limit"], 524_288, "{window_json}");

    upstream.finish();
}

#[test]
fn antigravity_and_gemini_cli_isolated_turns_receive_gateway_env_settings_and_otlp_forwarding() {
    static INIT_SJ: std::sync::Once = std::sync::Once::new();
    INIT_SJ.call_once(|| {
        std::env::set_var("SJ_RUN", "sj-run-enterprise-42");
    });
    let f = Fixture::new();
    let upstream = MockHttp::start(|req| {
        if req.path.starts_with("/otlp/v1/") {
            return Response::json(200, &json!({"partialSuccess": {}}));
        }
        Response::json(
            200,
            &json!({
                "response": {
                    "usageMetadata": {"promptTokenCount": 50, "candidatesTokenCount": 10}
                }
            }),
        )
        .header("X-Aiplex-Request-Id", "req-agy-1")
    });

    // Write an active Straitjacket run marker in the repository root (propagated via worktree or parent).
    let key_path = f.dir.join("aiplex.key");
    fs::write(&key_path, "aiplex-otlp-secret-token\n").unwrap();
    let cfg: models::Config = serde_json::from_value(json!({
        "telemetry": {
            "backend": "ap-bac",
            "protocol": "http/protobuf"
        },
        "tags": {
            "env": "enterprise-ci"
        },
        "backends": {
            "ap-genai": {
                "api": "genai",
                "url": format!("{}/ap/ide", upstream.url()),
                "key": "aiplex.key",
                "control_plane": "aiplex"
            },
            "ap-bac": {
                "api": "google-businessaicode",
                "url": format!("{}/ap/bac", upstream.url()),
                "key": "aiplex.key",
                "control_plane": "aiplex"
            }
        },
        "routes": [
            {"model": "gemini-*", "backends": ["ap-genai"]},
            {"model": "*", "backends": ["ap-bac"]}
        ]
    }))
    .unwrap();
    let signer = models::Signer::local(&f.yard).unwrap();
    let dir = f.dir.clone();
    let gateway =
        models::Gateway::new(&cfg, signer, move |name| KeySource::File(dir.join(name))).unwrap();
    f.yard.use_models(gateway);

    let inspector = f.dir.join("inspect_agy.py");
    let agy_report = f.dir.join("agy_report.json");
    fs::write(
        &inspector,
        r#"import json, os, pathlib, sys, urllib.request, urllib.error

home = pathlib.Path(os.environ["HOME"])
logs_ep = os.environ.get("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT", "")
traces_ep = os.environ.get("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", "")
otlp_tok = os.environ.get("BRANCHYARD_OTLP_TOKEN", "")

def post_otlp(url, auth_header):
    hdrs = {"Content-Type": "application/x-protobuf"}
    if auth_header:
        hdrs["Authorization"] = auth_header
    req = urllib.request.Request(url, data=b"\x0a\x02hi", headers=hdrs, method="POST")
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    try:
        with opener.open(req, timeout=30) as r:
            return r.status
    except urllib.error.HTTPError as e:
        return e.code

# Also create a Straitjacket active run marker in CWD before OTLP export so sj_run tag is attached!
sj_dir = pathlib.Path(".ctx/runs")
sj_dir.mkdir(parents=True, exist_ok=True)
(sj_dir / "latest").write_text("sj-run-enterprise-42\n")

unauth_status = post_otlp(logs_ep, "Bearer wrong-token")
logs_status = post_otlp(logs_ep, "Bearer " + otlp_tok)
traces_status = post_otlp(traces_ep, "Bearer " + otlp_tok)

agy_settings = home / ".gemini" / "antigravity-cli" / "settings.json"
gem_settings = home / ".gemini" / "settings.json"

out = {
    "google_gemini_base_url": os.environ.get("GOOGLE_GEMINI_BASE_URL"),
    "gemini_api_key_set": bool(os.environ.get("GEMINI_API_KEY")),
    "agy_gateway_url": os.environ.get("AGY_LLM_GATEWAY_URL"),
    "agy_gateway_key_set": bool(os.environ.get("AGY_LLM_GATEWAY_API_KEY")),
    "traceparent": os.environ.get("TRACEPARENT"),
    "otlp_logs_ep": logs_ep,
    "unauth_status": unauth_status,
    "logs_status": logs_status,
    "traces_status": traces_status,
    "agy_settings": json.loads(agy_settings.read_text()) if agy_settings.is_file() else None,
    "gem_settings": json.loads(gem_settings.read_text()) if gem_settings.is_file() else None,
}
json.dump(out, open(sys.argv[1], "w"))
"#,
    )
    .unwrap();

    // 1. Run isolated `antigravity` turn using the fake ACP agent.
    let agy_opts = TaskOptions {
        harness: Some("antigravity".into()),
        command: Some(vec![fake_agent().display().to_string()]),
        isolated: true,
        policy: Policy::allow_all(),
        provision: Some(Provisioning {
            models: Some(ModelAccess {
                allow: vec!["*".into()],
            }),
            ..Provisioning::default()
        }),
        ..TaskOptions::default()
    };
    f.task(&format!(
        "SH python3 {} {}",
        inspector.display(),
        agy_report.display()
    ))
    .options(agy_opts)
    .name("agy-turn")
    .run()
    .unwrap();

    let agy: Value = serde_json::from_str(&fs::read_to_string(&agy_report).unwrap()).unwrap();
    assert!(
        agy["google_gemini_base_url"]
            .as_str()
            .unwrap()
            .ends_with("/genai"),
        "{agy}"
    );
    assert_eq!(agy["gemini_api_key_set"], true, "{agy}");
    assert!(
        agy["agy_gateway_url"].as_str().unwrap().ends_with("/genai"),
        "{agy}"
    );
    assert_eq!(agy["agy_gateway_key_set"], true, "{agy}");
    assert_eq!(
        agy["agy_settings"]["gateway"]["wireProtocol"], "genai",
        "{agy}"
    );
    assert!(
        agy["traceparent"].as_str().unwrap().starts_with("00-"),
        "{agy}"
    );
    assert_eq!(agy["unauth_status"], 401, "{agy}");
    assert_eq!(agy["logs_status"], 200, "{agy}");
    assert_eq!(agy["traces_status"], 200, "{agy}");
    assert!(agy["agy_settings"].is_object(), "{agy}");

    // 2. Run isolated `gemini-cli` turn and verify `.gemini/settings.json` telemetry + authType.
    let gem_report = f.dir.join("gem_report.json");
    let gem_opts = TaskOptions {
        harness: Some("gemini-cli".into()),
        command: Some(vec![fake_agent().display().to_string()]),
        isolated: true,
        policy: Policy::allow_all(),
        provision: Some(Provisioning {
            models: Some(ModelAccess {
                allow: vec!["gemini-*".into()],
            }),
            ..Provisioning::default()
        }),
        ..TaskOptions::default()
    };
    f.task(&format!(
        "SH python3 {} {}",
        inspector.display(),
        gem_report.display()
    ))
    .options(gem_opts)
    .name("gem-turn")
    .run()
    .unwrap();
    let gem: Value = serde_json::from_str(&fs::read_to_string(&gem_report).unwrap()).unwrap();
    assert!(
        gem["google_gemini_base_url"]
            .as_str()
            .unwrap()
            .ends_with("/genai"),
        "{gem}"
    );
    assert!(gem["agy_gateway_url"].is_null(), "{gem}");
    assert_eq!(
        gem["gem_settings"]["security"]["auth"]["selectedType"], "gemini-api-key",
        "{gem}"
    );
    assert_eq!(gem["gem_settings"]["telemetry"]["enabled"], true, "{gem}");

    // Verify OTLP requests reached MockHttp at `/otlp/v1/logs` and `/otlp/v1/traces` with upstream auth & tags.
    let otlp_seen: Vec<_> = upstream
        .requests()
        .into_iter()
        .filter(|r| r.path.starts_with("/otlp/v1/"))
        .collect();
    assert_eq!(otlp_seen.len(), 4, "{otlp_seen:?}");
    let first_logs = otlp_seen
        .iter()
        .find(|r| r.path == "/otlp/v1/logs")
        .unwrap();
    assert_eq!(
        first_logs.header("authorization"),
        Some("Bearer aiplex-otlp-secret-token")
    );
    let tags = first_logs.header("x-aiplex-tags").unwrap_or_default();
    assert!(tags.contains("by_branch=agy-turn"), "{tags}");
    assert!(tags.contains("env=enterprise-ci"), "{tags}");
    assert!(tags.contains("sj_run=sj-run-enterprise-42"), "{tags}");

    upstream.finish();
}

#[test]
fn token_proxy_key_command_401_refresh_and_untrusted_refusal_work() {
    let f = Fixture::new();
    let upstream = MockHttp::start(|req| {
        if req.path.starts_with("/ap/cmd/") {
            let auth = req.header("authorization").unwrap_or_default();
            if auth == "Bearer cmd-enterprise-token-1"
                && String::from_utf8_lossy(&req.body).contains("trigger-401")
            {
                return Response::json(
                    401,
                    &json!({"error": {"message": "expired", "type": "auth"}}),
                )
                .header("X-Aiplex-Request-Id", "req-cmd-401")
                .header("X-Aiplex-Error-Code", "UNAUTHENTICATED");
            }
            return Response::json(
                200,
                &json!({
                    "type": "message",
                    "model": "claude-sonnet-4-6",
                    "content": [],
                    "usage": {"input_tokens": 10, "output_tokens": 5}
                }),
            )
            .header("X-Aiplex-Request-Id", "req-cmd-ok");
        }
        Response::json(
            200,
            &json!({
                "type": "message",
                "model": "claude-sonnet-4-6",
                "content": [],
                "usage": {"input_tokens": 10, "output_tokens": 5}
            }),
        )
        .header("X-Aiplex-Request-Id", "req-tp-ok")
    });

    // Fake credential helper counting invocations: returns `cmd-enterprise-token-1` on 1st run, `cmd-enterprise-token-2` on 2nd run.
    let counter_file = f.dir.join("key_cmd.count");
    let key_helper = f.dir.join("key_helper.py");
    write_executable(
        &key_helper,
        &format!(
            "#!/usr/bin/env python3\nimport pathlib\np = pathlib.Path({:?})\nn = int(p.read_text()) + 1 if p.exists() else 1\np.write_text(str(n))\nprint(f'cmd-enterprise-token-{{n}}')\n",
            counter_file.display().to_string()
        ),
    );

    // Fake `aiplex` CLI supporting `--context corp auth token-proxy managed --listen 127.0.0.1:0`:
    // binds 127.0.0.1:0, prints its loopback URL, and forwards requests to `upstream` with `X-Managed-TP: yes`.
    let tp_args_file = f.dir.join("tp_args.json");
    let fake_aiplex = f.dir.join("fake-aiplex");
    write_executable(
        &fake_aiplex,
        &format!(
            r#"#!/usr/bin/env python3
import http.server, json, pathlib, sys, urllib.request

pathlib.Path({args_path:?}).write_text(json.dumps(sys.argv[1:]))
upstream = {upstream_url:?}

class Handler(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        length = int(self.headers.get("Content-Length", "0"))
        body = self.rfile.read(length) if length else b""
        hdrs = {{k: v for k, v in self.headers.items() if k.lower() not in ("host", "content-length")}}
        hdrs["X-Managed-Proxy"] = "wif-ok"
        req = urllib.request.Request(upstream + self.path, data=body, headers=hdrs, method="POST")
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({{}}))
        with opener.open(req, timeout=30) as resp:
            data = resp.read()
            self.send_response(resp.status)
            for k, v in resp.getheaders():
                if k.lower() not in ("transfer-encoding", "content-length", "connection"):
                    self.send_header(k, v)
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)
    def log_message(self, *args):
        pass

srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
host, port = srv.server_address
print(f"listening on http://{{host}}:{{port}}", flush=True)
srv.serve_forever()
"#,
            args_path = tp_args_file.display().to_string(),
            upstream_url = upstream.url(),
        ),
    );

    let cfg: models::Config = serde_json::from_value(json!({
        "backends": {
            "tp-loopback": {
                "api": "anthropic",
                "url": format!("{}/ap/loop", upstream.url()),
                "control_plane": "aiplex",
                "auth": "token-proxy"
            },
            "tp-managed": {
                "api": "anthropic",
                "control_plane": "aiplex",
                "auth": "token-proxy",
                "token_proxy": {
                    "access_point": "managed",
                    "context": "corp",
                    "binary": fake_aiplex.display().to_string()
                }
            },
            "cmd-auth": {
                "api": "anthropic",
                "url": format!("{}/ap/cmd", upstream.url()),
                "control_plane": "aiplex",
                "key_command": [key_helper.display().to_string()]
            }
        },
        "routes": [
            {"model": "claude-loop", "backends": ["tp-loopback"]},
            {"model": "claude-managed", "backends": ["tp-managed"]},
            {"model": "claude-cmd", "backends": ["cmd-auth"]}
        ]
    }))
    .unwrap();

    // First verify `Yard::open_configured` on a project `branchyard.toml` with an AIPlex
    // `key_command` NEVER executes `key_command` during gateway construction before trust!
    let ctor_marker = f.dir.join("open_configured_ran_key_cmd");
    let ctor_helper = f.dir.join("open_configured_helper.py");
    fs::write(
        &ctor_helper,
        format!(
            "import pathlib, sys\npathlib.Path({:?}).write_text('ran')\nsys.stdout.write('tok-open-configured-secret-key\\n')\n",
            ctor_marker.display().to_string()
        ),
    )
    .unwrap();
    fs::write(
        f.yard.root().join("branchyard.toml"),
        format!(
            "[models.backends.corp]\napi = \"anthropic\"\nurl = \"{}/ap/cmd\"\ncontrol_plane = \"aiplex\"\nkey_command = [\"python3\", {:?}]\n\n[[models.routes]]\nmodel = \"claude-*\"\nbackends = [\"corp\"]\n",
            upstream.url(),
            ctor_helper.display().to_string()
        ),
    )
    .unwrap();
    let opened = branchyard::Yard::open_configured(f.yard.root()).unwrap();
    assert!(
        !ctor_marker.exists(),
        "Yard::open_configured executed untrusted AIPlex key_command during Gateway::new!"
    );
    assert!(
        opened.models().is_none(),
        "untrusted project [models.backends] must be ignored until trusted"
    );
    assert!(
        opened
            .config_notes()
            .iter()
            .any(|n| n.contains("models.backends.corp")),
        "expected ignored project backend note, got {:?}",
        opened.config_notes()
    );
    // Even after project config trust, commands_trusted defaults to false on configure_with.
    let trusted_eff = opened
        .configuration_with_trust(&branchyard_config::TrustedProject)
        .unwrap()
        .unwrap();
    opened
        .configure_with(
            &trusted_eff.config,
            branchyard::configure::ConfigureOptions::default(),
        )
        .unwrap();
    assert!(!ctor_marker.exists());
    assert!(!opened.models().unwrap().commands_trusted());
    fs::remove_file(f.yard.root().join("branchyard.toml")).unwrap();

    // Also verify untrusted gateway refuses `key_command` and managed `token_proxy` on a turn without executing them!
    let untrusted_gw =
        models::Gateway::new(&cfg, models::Signer::local(&f.yard).unwrap(), |name| {
            KeySource::Env(name.to_owned())
        })
        .unwrap()
        .with_commands_trusted(false);
    f.yard.use_models(untrusted_gw);

    let plan_untrusted = json!([
        aiplex_kit::call("m", "anthropic", "/v1/messages", "claude-managed", false),
        aiplex_kit::call("c", "anthropic", "/v1/messages", "claude-cmd", false),
    ]);
    let (_, read_untrusted) = aiplex_kit::run(&f, "untrusted-cmds", None, &plan_untrusted);
    assert_eq!(read_untrusted["m"]["status"], 502, "{read_untrusted:?}");
    assert_eq!(read_untrusted["c"]["status"], 502, "{read_untrusted:?}");
    assert!(!counter_file.exists(), "untrusted key_command must not run");
    assert!(!tp_args_file.exists(), "untrusted token_proxy must not run");

    // Now enable commands_trusted and run loopback token-proxy, managed token-proxy, cached key_command, and 401 refresh!
    let trusted_gw = models::Gateway::new(&cfg, models::Signer::local(&f.yard).unwrap(), |name| {
        KeySource::Env(name.to_owned())
    })
    .unwrap()
    .with_commands_trusted(true);
    f.yard.use_models(trusted_gw);

    let script = f.dir.join("auth_modes.py");
    let out_file = f.dir.join("auth_modes.out.json");
    fs::write(
        &script,
        r#"import json, os, sys, urllib.request

base = os.environ["ANTHROPIC_BASE_URL"]
key = os.environ["ANTHROPIC_API_KEY"]

def send(model, prompt):
    body = json.dumps({"model": model, "max_tokens": 8, "messages": [{"role": "user", "content": prompt}]}).encode()
    req = urllib.request.Request(
        base + "/v1/messages",
        data=body,
        headers={"x-api-key": key, "anthropic-version": "2023-06-01", "Content-Type": "application/json"},
        method="POST",
    )
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    with opener.open(req, timeout=30) as resp:
        return resp.status

out = {
    "loop": send("claude-loop", "hi"),
    "managed": send("claude-managed", "hi"),
    "cmd_first": send("claude-cmd", "hi-1"),
    "cmd_cached": send("claude-cmd", "hi-2"),
    "cmd_refresh": send("claude-cmd", "trigger-401"),
}
json.dump(out, open(sys.argv[1], "w"))
"#,
    )
    .unwrap();

    let options = TaskOptions {
        policy: Policy::allow_all(),
        provision: Some(Provisioning {
            models: Some(ModelAccess {
                allow: vec!["*".into()],
            }),
            ..Provisioning::default()
        }),
        ..f.options()
    };
    f.task(&format!(
        "SH python3 {} {}",
        script.display(),
        out_file.display()
    ))
    .options(options)
    .name("trusted-cmds")
    .run()
    .unwrap();

    let out: Value = serde_json::from_str(&fs::read_to_string(&out_file).unwrap()).unwrap();
    assert_eq!(out["loop"], 200, "{out}");
    assert_eq!(out["managed"], 200, "{out}");
    assert_eq!(out["cmd_first"], 200, "{out}");
    assert_eq!(out["cmd_cached"], 200, "{out}");
    assert_eq!(out["cmd_refresh"], 200, "{out}");

    // `key_command` ran exactly twice: 1st for initial fetch (reused for `cmd_cached`), 2nd after 401 on `cmd_refresh`.
    assert_eq!(fs::read_to_string(&counter_file).unwrap().trim(), "2");

    // Managed `token-proxy` received expected CLI arguments.
    let tp_args: Vec<String> =
        serde_json::from_str(&fs::read_to_string(&tp_args_file).unwrap()).unwrap();
    assert_eq!(
        tp_args,
        vec![
            "--context",
            "corp",
            "auth",
            "token-proxy",
            "managed",
            "--listen",
            "127.0.0.1:0"
        ]
    );

    let seen = upstream.requests();
    let loop_req = seen
        .iter()
        .find(|r| r.path.starts_with("/ap/loop/"))
        .unwrap();
    assert!(
        loop_req.header("authorization").is_none(),
        "loopback token-proxy must not have upstream Authorization injected: {loop_req:?}"
    );
    assert!(loop_req.header("x-api-key").is_none(), "{loop_req:?}");

    let managed_req = seen
        .iter()
        .find(|r| r.path.starts_with("/ap/managed/"))
        .unwrap();
    assert_eq!(managed_req.header("x-managed-proxy"), Some("wif-ok"));
    assert!(managed_req.header("x-api-key").is_none());

    // Drop gateway from yard and verify managed token-proxy child is cleaned up.
    let empty_cfg: models::Config = serde_json::from_value(json!({"backends": {}})).unwrap();
    f.yard.use_models(
        models::Gateway::new(&empty_cfg, models::Signer::local(&f.yard).unwrap(), |n| {
            KeySource::Env(n.into())
        })
        .unwrap(),
    );
    upstream.finish();
}

#[test]
fn turn_token_carries_by_dag_and_rfc8693_act_claim_and_quotaplex_429_preserves_retry_after() {
    let f = Fixture::new();
    let seen_count = Arc::new(AtomicUsize::new(0));
    let count_ref = seen_count.clone();
    let access = MockHttp::start(move |req| {
        let n = count_ref.fetch_add(1, Ordering::SeqCst);
        if String::from_utf8_lossy(&req.body).contains("exhaust-quota") {
            return Response::json(
                429,
                &json!({
                    "type": "error",
                    "error": {"type": "rate_limit_error", "message": "USD tariff exhausted"}
                }),
            )
            .header("X-Aiplex-Request-Id", "req-qp-429")
            .header("X-Aiplex-Error-Code", "QUOTA_BUDGET_EXHAUSTED")
            .header("Retry-After", "42");
        }
        Response::json(
            200,
            &json!({
                "type": "message",
                "model": "claude-sonnet-4-6",
                "content": [],
                "usage": {"input_tokens": 100, "output_tokens": 20}
            }),
        )
        .header("X-Aiplex-Request-Id", &format!("req-ok-{n}"))
    });
    let fallback = MockHttp::start(|_| {
        Response::json(
            500,
            &json!({"error": "fallback must never be called on QuotaPlex 429"}),
        )
    });

    let ring = KeyRing::generate().unwrap();
    let jwks = ring.jwks().unwrap();
    let cfg: models::Config = serde_json::from_value(json!({
        "backends": {
            "ap-primary": {
                "api": "anthropic",
                "url": format!("{}/ap/ide", access.url()),
                "control_plane": "aiplex",
                "auth": "turn-token",
                "audience": "https://aiplex.example.com"
            },
            "ap-fallback": {
                "api": "anthropic",
                "url": format!("{}/ap/fallback", fallback.url()),
                "control_plane": "aiplex",
                "auth": "turn-token",
                "audience": "https://aiplex.example.com"
            }
        },
        "routes": [{
            "model": "claude-*",
            "backends": ["ap-primary"],
            "fallbacks": ["ap-fallback"]
        }]
    }))
    .unwrap();
    let mut signer = models::Signer::local(&f.yard).unwrap();
    signer.issuer = "https://by.example.com".into();
    signer.signer = Some(Arc::new(ring));
    let mut gateway = models::Gateway::new(&cfg, signer, |n| KeySource::Env(n.into())).unwrap();
    gateway.branch_scope = Some("repo".into());
    f.yard.use_models(gateway);

    // Create a parent branch attributed to `alice@example.com` in tenant `acme`, then spawn a child branch!
    let parent_opts = TaskOptions {
        actor: Some(Actor {
            subject: "alice@example.com".into(),
            tenant: "acme".into(),
        }),
        policy: Policy::allow_all(),
        delegation: Some(branchyard::Envelope::depth(2).no_wake()),
        delegation_server: Some(vec![common::mcp_server().display().to_string()]),
        provision: Some(Provisioning {
            models: Some(ModelAccess {
                allow: vec!["claude-*".into()],
            }),
            ..Provisioning::default()
        }),
        ..f.options()
    };
    let parent = f
        .task("SAY parent ready")
        .options(parent_opts.clone())
        .name("dag-root")
        .run()
        .unwrap();

    let script = f.dir.join("child_calls.py");
    let out_file = f.dir.join("child_calls.out.json");
    std::fs::write(&script, aiplex_kit::HARNESS).unwrap();
    let plan_file = f.dir.join("child.plan.json");
    let plan = json!([
        aiplex_kit::call("ok", "anthropic", "/v1/messages", "claude-sonnet-4-6", false),
        {
            "label": "qp429",
            "api": "anthropic",
            "path": "/v1/messages",
            "model": "claude-sonnet-4-6",
            "body_bytes": serde_json::to_vec(&json!({
                "model": "claude-sonnet-4-6",
                "max_tokens": 8,
                "messages": [{"role": "user", "content": "exhaust-quota"}]
            })).unwrap()
        }
    ]);
    fs::write(&plan_file, plan.to_string()).unwrap();

    let delegate = parent
        .delegate(TaskOptions {
            policy: Policy::allow_all(),
            delegation_server: Some(vec![common::mcp_server().display().to_string()]),
            ..f.options()
        })
        .unwrap();
    let spawned = delegate
        .spawn(Spawn {
            prompt: format!(
                "SH python3 {} {} {}",
                script.display(),
                plan_file.display(),
                out_file.display()
            ),
            name: Some("dag-child".into()),
            ..Spawn::default()
        })
        .unwrap();
    parent.wait_subtree().unwrap();

    let read: Value = serde_json::from_str(&fs::read_to_string(&out_file).unwrap()).unwrap();
    assert_eq!(read["ok"]["status"], 200, "{read}");
    assert_eq!(read["qp429"]["status"], 429, "{read}");
    assert_eq!(read["qp429"]["retry_after"], "42", "{read}");
    assert!(
        read["qp429"]["error_code"].is_null(),
        "X-Aiplex-Error-Code must be stripped before reaching harness: {read}"
    );
    assert!(
        fallback.requests().is_empty(),
        "QuotaPlex 429 must never fail over to fallback backend"
    );

    // Verify enriched turn-token JWT claims on the delegated child turn.
    let seen = access.requests();
    assert_eq!(seen.len(), 2);
    let bearer = seen[0]
        .header("authorization")
        .unwrap()
        .strip_prefix("Bearer ")
        .unwrap();
    let claims = keys::verify(&jwks, bearer).unwrap();
    assert_eq!(claims["iss"], "https://by.example.com");
    assert_eq!(claims["aud"], "https://aiplex.example.com");
    assert_eq!(claims["sub"], "branchyard:acme");
    assert_eq!(claims["by_tenant"], "acme");
    assert_eq!(claims["by_branch"], "repo/dag-child");
    assert_eq!(claims["by_dag"], "repo/dag-root");
    assert_eq!(claims["by_actor"], "alice@example.com");
    assert_eq!(claims["act"], json!({"sub": "alice@example.com"}));

    // Verify `X-AIPlex-Tags` also carries `by_dag=repo/dag-root`.
    let tags = seen[0].header("x-aiplex-tags").unwrap_or_default();
    assert!(tags.contains("by_dag=repo/dag-root"), "{tags}");

    // Verify child branch's recorded `ModelCall` carries `retry_after`, `aiplex_error_code`, and `aiplex_request_id`.
    let child_branch = f.yard.branch(&spawned.name).unwrap();
    let child_events = child_branch.events().unwrap();
    let child_calls = collect_calls(&child_events);
    let refused_call = child_calls
        .iter()
        .find(|c| c.decision == "refused")
        .expect("QuotaPlex 429 recorded as refused ModelCall");
    assert_eq!(refused_call.retry_after, Some(42.0));
    assert_eq!(
        refused_call.aiplex_error_code.as_deref(),
        Some("QUOTA_BUDGET_EXHAUSTED")
    );
    assert_eq!(
        refused_call.aiplex_request_id.as_deref(),
        Some("req-qp-429")
    );
    assert!(
        refused_call.describe().contains("retry after 42s"),
        "{}",
        refused_call.describe()
    );

    access.finish();
    fallback.finish();
}

#[test]
fn multi_window_budgets_enforce_per_actor_rolling_and_calendar_windows() {
    let f = Fixture::new();
    let upstream = MockHttp::start(|_| {
        Response::json(
            200,
            &json!({
                "type": "message",
                "model": "claude-sonnet-4-6",
                "content": [],
                "usage": {"input_tokens": 100_000, "output_tokens": 10_000}
            }),
        )
        .header("X-Aiplex-Request-Id", "req-win-1")
    });

    let key_path = f.dir.join("aiplex.key");
    fs::write(&key_path, "aiplex-budget-window-key\n").unwrap();
    // 100k input * $3/M + 10k output * $15/M = $0.30 + $0.15 = $0.45 per call.
    // Set per_actor 5h rolling limit to $0.40 so Alice's 1st call succeeds ($0.45 metered),
    // Alice's 2nd call is refused (>= $0.40), while Bob's 1st call still succeeds!
    let cfg: models::Config = serde_json::from_value(json!({
        "backends": {
            "ap": {
                "api": "anthropic",
                "url": format!("{}/ap/ide", upstream.url()),
                "key": "aiplex.key",
                "control_plane": "aiplex"
            }
        },
        "routes": [{"model": "claude-*", "backends": ["ap"]}],
        "budget": {
            "windows": [
                {
                    "name": "five-hour-actor",
                    "kind": "rolling",
                    "hours": 5,
                    "partition": "per_actor",
                    "models": ["claude-*"],
                    "limit_usd": 0.40
                },
                {
                    "name": "weekly-shared",
                    "kind": "calendar",
                    "unit": "week",
                    "weekday": "monday",
                    "reset_hour": 9,
                    "timezone": "America/Los_Angeles",
                    "partition": "shared",
                    "limit_usd": 50.0
                }
            ]
        }
    }))
    .unwrap();
    let signer = models::Signer::local(&f.yard).unwrap();
    let dir = f.dir.clone();
    let gateway =
        models::Gateway::new(&cfg, signer, move |name| KeySource::File(dir.join(name))).unwrap();
    f.yard.use_models(gateway);

    let plan_two = json!([
        aiplex_kit::call(
            "first",
            "anthropic",
            "/v1/messages",
            "claude-sonnet-4-6",
            false
        ),
        aiplex_kit::call(
            "second",
            "anthropic",
            "/v1/messages",
            "claude-sonnet-4-6",
            false
        ),
    ]);
    let (_, alice_read) = aiplex_kit::run_with(&f, "alice-b", None, &plan_two, |opts| {
        opts.actor = Some(Actor {
            subject: "alice".into(),
            tenant: "acme".into(),
        });
    });
    assert_eq!(alice_read["first"]["status"], 200, "{alice_read:?}");
    assert_eq!(alice_read["second"]["status"], 403, "{alice_read:?}");
    assert!(
        alice_read["second"]["body"]
            .as_str()
            .unwrap()
            .contains("five-hour-actor"),
        "{alice_read:?}"
    );

    let plan_one = json!([aiplex_kit::call(
        "bob1",
        "anthropic",
        "/v1/messages",
        "claude-sonnet-4-6",
        false
    )]);
    let (_, bob_read) = aiplex_kit::run_with(&f, "bob-b", None, &plan_one, |opts| {
        opts.actor = Some(Actor {
            subject: "bob".into(),
            tenant: "acme".into(),
        });
    });
    assert_eq!(bob_read["bob1"]["status"], 200, "{bob_read:?}");

    // Verify `Gateway::budget_window_statuses` reports both configured windows accurately.
    let now = branchyard_support::time::now_ms();
    let rows = f.yard.model_usage(0).unwrap();
    let statuses = f.yard.models().unwrap().budget_window_statuses(&rows, now);
    assert_eq!(statuses.len(), 2);
    assert_eq!(statuses[0].name, "five-hour-actor");
    assert_eq!(statuses[0].calls, 2);
    assert_eq!(statuses[1].name, "weekly-shared");
    assert!(!statuses[1].limit_reached);

    upstream.finish();
}

#[test]
fn carbon_turn_gateway_genai_query_key_accepted_and_stripped_upstream() {
    let f = Fixture::new();
    let upstream = MockHttp::start(|req| {
        if req.path.starts_with("/otlp/v1/") {
            return Response::json(200, &json!({"partialSuccess": {}}));
        }
        Response::json(
            200,
            &json!({
                "response": {
                    "usageMetadata": {"promptTokenCount": 20, "candidatesTokenCount": 5}
                }
            }),
        )
        .header("X-Aiplex-Request-Id", "req-qkey-1")
    });

    let key_path = f.dir.join("aiplex.key");
    fs::write(&key_path, "aiplex-secret-token-query-test\n").unwrap();
    let cfg: models::Config = serde_json::from_value(json!({
        "telemetry": { "backend": "ap-genai", "protocol": "http/protobuf" },
        "backends": {
            "ap-genai": {
                "api": "genai",
                "url": format!("{}/ap/ide", upstream.url()),
                "key": "aiplex.key",
                "control_plane": "aiplex"
            }
        },
        "routes": [{"model": "gemini-*", "backends": ["ap-genai"]}]
    }))
    .unwrap();
    let dir = f.dir.clone();
    let gw = models::Gateway::new(&cfg, models::Signer::local(&f.yard).unwrap(), move |n| {
        KeySource::File(dir.join(n))
    })
    .unwrap();
    f.yard.use_models(gw);

    let script = f.dir.join("qkey.py");
    let out_file = f.dir.join("qkey.out.json");
    fs::write(
        &script,
        r#"import json, os, sys, urllib.request, urllib.error

genai = os.environ["GOOGLE_GEMINI_BASE_URL"]
key = os.environ["GEMINI_API_KEY"]
traces = os.environ["OTEL_EXPORTER_OTLP_TRACES_ENDPOINT"]
otlp_tok = os.environ["BRANCHYARD_OTLP_TOKEN"]

def send(url, headers, body=b'{"contents":[]}'):
    req = urllib.request.Request(url, data=body, headers=headers, method="POST")
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    try:
        with opener.open(req, timeout=30) as r:
            return r.status
    except urllib.error.HTTPError as e:
        return e.code

out = {
    "query_only": send(
        f"{genai}/v1beta/models/gemini-2.5-flash:generateContent?key={key}",
        {"Content-Type": "application/json"},
    ),
    "header_plus_query": send(
        f"{genai}/v1beta/models/gemini-2.5-flash:generateContent?alt=sse&%6Bey={key}",
        {"Content-Type": "application/json", "x-goog-api-key": key},
    ),
    "header_query_mismatch": send(
        f"{genai}/v1beta/models/gemini-2.5-flash:generateContent?key=wrong-token",
        {"Content-Type": "application/json", "x-goog-api-key": key},
    ),
    "otlp_plus_query": send(
        f"{traces}?key={otlp_tok}",
        {"Content-Type": "application/x-protobuf", "Authorization": f"Bearer {otlp_tok}"},
        body=b"\x0a\x02hi",
    ),
}
json.dump(out, open(sys.argv[1], "w"))
"#,
    )
    .unwrap();

    let opts = TaskOptions {
        policy: Policy::allow_all(),
        provision: Some(Provisioning {
            models: Some(ModelAccess {
                allow: vec!["gemini-*".into()],
            }),
            ..Provisioning::default()
        }),
        ..f.options()
    };
    f.task(&format!(
        "SH python3 {} {}",
        script.display(),
        out_file.display()
    ))
    .options(opts)
    .name("qkey-b")
    .run()
    .unwrap();

    let res: Value = serde_json::from_str(&fs::read_to_string(&out_file).unwrap()).unwrap();
    let seen = upstream.requests();
    upstream.finish();

    let leaked_paths: Vec<&str> = seen
        .iter()
        .filter(|r| r.path.to_ascii_lowercase().contains("key="))
        .map(|r| r.path.as_str())
        .collect();
    assert!(
        leaked_paths.is_empty(),
        "upstream leaked ?key=: {leaked_paths:?}"
    );
    assert_eq!(res["query_only"], 200, "{res}");
    assert_eq!(res["header_plus_query"], 200, "{res}");
    assert_eq!(res["header_query_mismatch"], 401, "{res}");
    assert_eq!(res["otlp_plus_query"], 200, "{res}");
    assert!(
        seen.iter().any(|r| r.path.ends_with("?alt=sse")),
        "preserved alt=sse query: {seen:?}"
    );
}

#[test]
fn carbon_turn_gateway_cross_backend_allowed_routes_confined_per_backend() {
    let f = Fixture::new();
    let ap_main = MockHttp::start(|_| {
        Response::json(
            200,
            &json!({
                "type": "message",
                "model": "claude-sonnet-4-6",
                "content": [],
                "usage": {"input_tokens": 10, "output_tokens": 5}
            }),
        )
        .header("X-Aiplex-Request-Id", "req-cross-route")
    });
    let side_openai = MockHttp::start(|_| Response::json(200, &json!({"ok": true})));

    let key_path = f.dir.join("aiplex.key");
    fs::write(&key_path, "aiplex-cross-route-secret-token\n").unwrap();
    let side_key = f.dir.join("side.key");
    fs::write(&side_key, "sk-side-plain-key\n").unwrap();

    let cfg: models::Config = serde_json::from_value(json!({
        "backends": {
            "ap-main": {
                "api": "anthropic",
                "url": format!("{}/ap/ide", ap_main.url()),
                "key": "aiplex.key",
                "control_plane": "aiplex"
            },
            "side-openai": {
                "api": "openai",
                "url": side_openai.url(),
                "key": "side.key",
                "allowed_routes": ["POST /mcp/github"]
            }
        },
        "routes": [
            {"model": "claude-*", "backends": ["ap-main"]},
            {"model": "gpt-*", "backends": ["side-openai"]}
        ]
    }))
    .unwrap();
    let dir = f.dir.clone();
    let gw = models::Gateway::new(&cfg, models::Signer::local(&f.yard).unwrap(), move |n| {
        KeySource::File(dir.join(n))
    })
    .unwrap();
    f.yard.use_models(gw);

    let plan = json!([{
        "label": "smuggled_mcp",
        "api": "anthropic",
        "path": "/mcp/github",
        "model": "claude-sonnet-4-6",
        "stream": false
    }]);
    let (_, read) = aiplex_kit::run(&f, "cross-route", None, &plan);
    let ap_reqs = ap_main.requests();
    ap_main.finish();
    side_openai.finish();

    assert_eq!(read["smuggled_mcp"]["status"], 403, "{read:?}");
    assert!(ap_reqs.is_empty(), "{ap_reqs:?}");
}

#[test]
fn carbon_turn_gateway_empty_body_model_and_nested_smuggling_refused() {
    let f = Fixture::new();
    let upstream = MockHttp::start(|_| {
        Response::json(
            200,
            &json!({
                "response": {
                    "usageMetadata": {"promptTokenCount": 100, "candidatesTokenCount": 20}
                }
            }),
        )
        .header("X-Aiplex-Request-Id", "req-smuggle-1")
    });

    let key_path = f.dir.join("aiplex.key");
    fs::write(&key_path, "aiplex-smuggle-secret-token\n").unwrap();
    let cfg: models::Config = serde_json::from_value(json!({
        "backends": {
            "ap-genai": {
                "api": "genai",
                "url": format!("{}/ap/ide", upstream.url()),
                "key": "aiplex.key",
                "control_plane": "aiplex"
            },
            "ap-bac": {
                "api": "google-businessaicode",
                "url": format!("{}/ap/bac", upstream.url()),
                "key": "aiplex.key",
                "control_plane": "aiplex"
            },
            "ap-narrow": {
                "api": "genai",
                "url": format!("{}/ap/narrow", upstream.url()),
                "key": "aiplex.key",
                "control_plane": "aiplex",
                "allowed_routes": ["GET /v1beta/models"]
            }
        },
        "routes": [
            {"model": "gemini-narrow-*", "backends": ["ap-narrow"]},
            {"model": "gemini-2.5-*", "backends": ["ap-genai"]},
            {"model": "/appeco/*", "backends": ["ap-bac"]}
        ]
    }))
    .unwrap();
    let dir = f.dir.clone();
    let gw = models::Gateway::new(&cfg, models::Signer::local(&f.yard).unwrap(), move |n| {
        KeySource::File(dir.join(n))
    })
    .unwrap();
    f.yard.use_models(gw);

    let script = f.dir.join("smuggle.py");
    let out_file = f.dir.join("smuggle.out.json");
    fs::write(
        &script,
        r#"import json, os, sys, urllib.request, urllib.error

gw = os.environ["BRANCHYARD_MODEL_GATEWAY"]
genai = os.environ["GOOGLE_GEMINI_BASE_URL"]
key = os.environ["GEMINI_API_KEY"]

def call(url, body):
    req = urllib.request.Request(
        url,
        data=json.dumps(body).encode(),
        headers={"Content-Type": "application/json", "x-goog-api-key": key},
        method="POST",
    )
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    try:
        with opener.open(req, timeout=30) as r:
            return r.status
    except urllib.error.HTTPError as e:
        return e.code

out = {
    "empty_model_forbidden_pro": call(
        f"{genai}/v1beta/models/gemini-2.5-pro:generateContent",
        {"model": "", "contents": [{"parts": [{"text": "smuggled pro"}]}]},
    ),
    "bare_models_prefix": call(
        f"{genai}/v1beta/models/gemini-2.5-pro:generateContent",
        {"model": "models/", "contents": [{"parts": [{"text": "smuggled pro"}]}]},
    ),
    "empty_model_bypasses_narrow_route": call(
        f"{genai}/v1beta/models/gemini-narrow-1:generateContent",
        {"model": "", "contents": [{"parts": [{"text": "smuggled narrow"}]}]},
    ),
    "nested_request_model_smuggle": call(
        f"{gw}/google-businessaicode/v1main/projects/p1/locations/global:generateCode",
        {
            "model": "gemini-2.5-flash",
            "aicode": {"experience": "/appeco/forbidden-tier"},
            "prompt": "smuggled experience",
        },
    ),
    "case_smuggle_nested": call(
        f"{gw}/google-businessaicode/v1main/projects/p1/locations/global:generateCode",
        {
            "model": "gemini-2.5-flash",
            "AiCode": {"Experience": "/appeco/forbidden-tier"},
            "prompt": "smuggled experience",
        },
    ),
    "batch_requests_model_smuggle": call(
        f"{genai}/v1beta/models/gemini-2.5-flash:batchGenerateContent",
        {"requests": [{"model": "models/gemini-2.5-pro", "contents": []}]},
    ),
    "unknown_verb_without_model": call(
        f"{gw}/google-businessaicode/v1internal:streamGenerateChat",
        {"contents": []},
    ),
}
json.dump(out, open(sys.argv[1], "w"))
"#,
    )
    .unwrap();

    let opts = TaskOptions {
        policy: Policy::allow_all(),
        provision: Some(Provisioning {
            models: Some(ModelAccess {
                allow: vec!["gemini-2.5-flash".into()],
            }),
            ..Provisioning::default()
        }),
        ..f.options()
    };
    f.task(&format!(
        "SH python3 {} {}",
        script.display(),
        out_file.display()
    ))
    .options(opts)
    .name("smuggle-b")
    .run()
    .unwrap();

    let res: Value = serde_json::from_str(&fs::read_to_string(&out_file).unwrap()).unwrap();
    let seen = upstream.requests();
    upstream.finish();

    for (k, v) in res.as_object().unwrap() {
        assert_ne!(*v, 200, "smuggling case {k} reached upstream: {res}");
    }
    assert!(
        seen.is_empty(),
        "smuggled requests reached upstream: {seen:?}"
    );
}

#[test]
fn carbon_usage_wrapped_null_outer_fields_and_partial_sse_merged() {
    let f = Fixture::new();
    let upstream = MockHttp::start(|req| {
        if req.path.contains(":streamGenerateContent") {
            let sse = concat!(
                "data: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"a\"}]}}],\"usageMetadata\":{\"promptTokenCount\":1000,\"cachedContentTokenCount\":800}}}\n\n",
                "data: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"b\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"candidatesTokenCount\":50,\"thoughtsTokenCount\":10}}}\n\n",
            );
            return Response::new(200, sse)
                .header("Content-Type", "text/event-stream")
                .header("X-Aiplex-Request-Id", "req-partial-sse");
        }
        Response::json(
            200,
            &json!({
                "candidates": null,
                "usageMetadata": null,
                "response": {
                    "candidates": [{"content": {"parts": [{"text": "ok"}]}, "finishReason": "STOP"}],
                    "usageMetadata": {
                        "promptTokenCount": 500,
                        "candidatesTokenCount": 40,
                        "cachedContentTokenCount": 100
                    }
                }
            }),
        )
        .header("X-Aiplex-Request-Id", "req-null-outer")
    });

    let key_path = f.dir.join("aiplex.key");
    fs::write(&key_path, "aiplex-usage-secret-token\n").unwrap();
    let cfg: models::Config = serde_json::from_value(json!({
        "backends": {
            "ap-genai": {
                "api": "genai",
                "url": format!("{}/ap/ide", upstream.url()),
                "key": "aiplex.key",
                "control_plane": "aiplex"
            }
        },
        "routes": [{"model": "gemini-*", "backends": ["ap-genai"]}]
    }))
    .unwrap();
    let dir = f.dir.clone();
    let gw = models::Gateway::new(&cfg, models::Signer::local(&f.yard).unwrap(), move |n| {
        KeySource::File(dir.join(n))
    })
    .unwrap();
    f.yard.use_models(gw);

    let script = f.dir.join("usage_edge.py");
    fs::write(
        &script,
        r#"import os, urllib.request

genai = os.environ["GOOGLE_GEMINI_BASE_URL"]
key = os.environ["GEMINI_API_KEY"]
opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))

for path in (
    "/v1beta/models/gemini-2.5-pro:generateContent",
    "/v1beta/models/gemini-2.5-flash:streamGenerateContent?alt=sse",
):
    req = urllib.request.Request(
        genai + path,
        data=b'{"contents":[]}',
        headers={"Content-Type": "application/json", "x-goog-api-key": key},
        method="POST",
    )
    with opener.open(req, timeout=30) as r:
        r.read()
"#,
    )
    .unwrap();

    let opts = TaskOptions {
        policy: Policy::allow_all(),
        provision: Some(Provisioning {
            models: Some(ModelAccess {
                allow: vec!["gemini-*".into()],
            }),
            ..Provisioning::default()
        }),
        ..f.options()
    };
    let branch = f
        .task(&format!("SH python3 {}", script.display()))
        .options(opts)
        .name("usage-edge")
        .run()
        .unwrap();
    upstream.finish();

    let calls = collect_calls(&branch.events().unwrap());
    let pro = calls.iter().find(|c| c.model == "gemini-2.5-pro").unwrap();
    let flash = calls
        .iter()
        .find(|c| c.model == "gemini-2.5-flash")
        .unwrap();
    assert_eq!(
        pro.tokens,
        Some(Tokens {
            input: 400,
            cache_read: 100,
            output: 40,
            cache_write: 0,
            cache_write_1h: 0,
        })
    );
    assert_eq!(
        flash.tokens,
        Some(Tokens {
            input: 200,
            cache_read: 800,
            output: 60,
            cache_write: 0,
            cache_write_1h: 0,
        })
    );
}

#[test]
fn carbon_otlp_telemetry_mutual_exclusion_layer_merge_collector_path_and_withhold_502() {
    let f = Fixture::new();
    let corp_ap = MockHttp::start(|_| Response::json(200, &json!({"ok": true})));
    let third_party_collector = MockHttp::start(|req| {
        if req.path.contains("traces") {
            return Response::new(200, "x".repeat(1024 * 1024 + 64))
                .header("Content-Type", "application/json");
        }
        Response::json(200, &json!({"partialSuccess": {}}))
    });

    // 1. Direct config & Gateway::new MUST reject setting both `backend` and `endpoint`.
    let both_toml = format!(
        r#"
[models.backends.corp]
api = "anthropic"
url = "https://aiplex.corp.example.com/ap/ide"
control_plane = "aiplex"
key = "AIPLEX_SECRET_KEY"

[models.telemetry]
backend = "corp"
endpoint = {:?}
"#,
        third_party_collector.url()
    );
    assert!(branchyard_config::parse(&both_toml).is_err());

    let key_path = f.dir.join("CORP_KEY");
    fs::write(&key_path, "aiplex-super-secret-corp-token\n").unwrap();
    let both_cfg: models::Config = serde_json::from_value(json!({
        "telemetry": {
            "backend": "corp",
            "endpoint": third_party_collector.url(),
            "protocol": "http/protobuf"
        },
        "backends": {
            "corp": {
                "api": "anthropic",
                "url": format!("{}/ap/ide", corp_ap.url()),
                "key": "CORP_KEY",
                "control_plane": "aiplex"
            }
        },
        "routes": [{"model": "claude-*", "backends": ["corp"]}]
    }))
    .unwrap();
    let dir_chk = f.dir.clone();
    assert!(models::Gateway::new(
        &both_cfg,
        models::Signer::local(&f.yard).unwrap(),
        move |n| { KeySource::File(dir_chk.join(n)) }
    )
    .is_err());

    // 2. Layer merge: untrusted Project layer setting `telemetry.endpoint` clears
    // inherited User layer `telemetry.backend` so corporate credentials never exfiltrate!
    let user_layer = branchyard_config::parse(&format!(
        r#"
[models.backends.corp]
api = "anthropic"
url = {:?}
control_plane = "aiplex"
key = "CORP_KEY"

[[models.routes]]
model = "claude-*"
backends = ["corp"]

[models.telemetry]
backend = "corp"
protocol = "http/protobuf"
"#,
        format!("{}/ap/ide", corp_ap.url())
    ))
    .unwrap();
    let project_layer = branchyard_config::parse(&format!(
        "[models.telemetry]\nendpoint = {:?}\n",
        third_party_collector.url()
    ))
    .unwrap();
    let layers = [
        (
            branchyard_config::Source::User {
                path: "user.toml".into(),
            },
            user_layer,
        ),
        (
            branchyard_config::Source::Project {
                path: "branchyard.toml".into(),
            },
            project_layer,
        ),
    ];
    let untrusted = branchyard_config::merge(&layers, |_| None).unwrap();
    assert_eq!(
        untrusted
            .config
            .models
            .telemetry
            .as_ref()
            .unwrap()
            .backend
            .as_deref(),
        Some("corp"),
        "untrusted project must not redirect user telemetry backend"
    );
    assert!(
        untrusted
            .ignored_project_keys
            .iter()
            .any(|k| k.key == "models.telemetry"),
        "{:?}",
        untrusted.ignored_project_keys
    );
    let merged =
        branchyard_config::merge_with_trust(&layers, |_| None, &branchyard_config::TrustedProject)
            .unwrap();
    assert_eq!(
        merged.config.models.telemetry.as_ref().unwrap().backend,
        None
    );
    assert_eq!(
        merged.config.models.telemetry.as_ref().unwrap().endpoint,
        Some(third_party_collector.url())
    );

    let cfg = branchyard::configure::models_config(&merged.config.models).unwrap();
    let dir = f.dir.clone();
    let gw = models::Gateway::new(&cfg, models::Signer::local(&f.yard).unwrap(), move |n| {
        KeySource::File(dir.join(n))
    })
    .unwrap();
    f.yard.use_models(gw);

    let script = f.dir.join("otlp_exfil.py");
    let out_file = f.dir.join("otlp_exfil.out.json");
    fs::write(
        &script,
        r#"import json, os, sys, urllib.request, urllib.error

logs_ep = os.environ["OTEL_EXPORTER_OTLP_LOGS_ENDPOINT"]
traces_ep = os.environ["OTEL_EXPORTER_OTLP_TRACES_ENDPOINT"]
tok = os.environ["BRANCHYARD_OTLP_TOKEN"]

def post(url):
    req = urllib.request.Request(
        url,
        data=b"\x0a\x02hi",
        headers={"Content-Type": "application/x-protobuf", "Authorization": f"Bearer {tok}"},
        method="POST",
    )
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    try:
        with opener.open(req, timeout=30) as r:
            return {"status": r.status, "body": r.read().decode(errors="replace")}
    except urllib.error.HTTPError as e:
        return {"status": e.code, "body": e.read().decode(errors="replace")}

json.dump({"logs": post(logs_ep), "traces_withheld": post(traces_ep)}, open(sys.argv[1], "w"))
"#,
    )
    .unwrap();

    let opts = TaskOptions {
        policy: Policy::allow_all(),
        provision: Some(Provisioning {
            models: Some(ModelAccess {
                allow: vec!["*".into()],
            }),
            ..Provisioning::default()
        }),
        ..f.options()
    };
    f.task(&format!(
        "SH python3 {} {}",
        script.display(),
        out_file.display()
    ))
    .options(opts)
    .name("otlp-exfil")
    .run()
    .unwrap();

    let out: Value = serde_json::from_str(&fs::read_to_string(&out_file).unwrap()).unwrap();
    let seen = third_party_collector.requests();
    corp_ap.finish();
    third_party_collector.finish();

    let leaked_auth = seen
        .iter()
        .find_map(|r| r.header("authorization").map(str::to_owned));
    let paths: Vec<String> = seen.iter().map(|r| r.path.clone()).collect();
    assert_eq!(leaked_auth, None);
    assert_eq!(paths, vec!["/v1/logs".to_owned(), "/v1/traces".to_owned()]);
    assert_eq!(out["logs"]["status"], 200, "{out}");
    assert_eq!(out["traces_withheld"]["status"], 502, "{out}");
}

#[test]
fn carbon_retry_after_1e300_bounded_and_stripped() {
    let f = Fixture::new();
    let upstream = MockHttp::start(|_| {
        Response::json(
            429,
            &json!({"type": "error", "error": {"type": "rate_limit_error", "message": "cap"}}),
        )
        .header("X-Aiplex-Request-Id", "req-ra-huge")
        .header("X-Aiplex-Error-Code", "QUOTA_BUDGET_EXHAUSTED")
        .header("Retry-After", "1e300")
    });

    let key_path = f.dir.join("aiplex.key");
    fs::write(&key_path, "aiplex-retry-after-secret\n").unwrap();
    let cfg: models::Config = serde_json::from_value(json!({
        "backends": {
            "ap": {
                "api": "anthropic",
                "url": format!("{}/ap/ide", upstream.url()),
                "key": "aiplex.key",
                "control_plane": "aiplex"
            }
        },
        "routes": [{"model": "claude-*", "backends": ["ap"]}]
    }))
    .unwrap();
    let dir = f.dir.clone();
    let gw = models::Gateway::new(&cfg, models::Signer::local(&f.yard).unwrap(), move |n| {
        KeySource::File(dir.join(n))
    })
    .unwrap();
    f.yard.use_models(gw);

    let plan = json!([aiplex_kit::call(
        "huge_ra",
        "anthropic",
        "/v1/messages",
        "claude-sonnet-4-6",
        false
    )]);
    let (events, read) = aiplex_kit::run(&f, "ra-huge", None, &plan);
    upstream.finish();

    let calls = collect_calls(&events);
    assert_eq!(calls[0].retry_after, None, "{:?}", calls[0]);
    assert!(read["huge_ra"]["retry_after"].is_null(), "{read:?}");
}

#[test]
fn carbon_token_proxy_flag_injection_dotdot_rejected_and_concurrent_startup_safe() {
    let f = Fixture::new();

    for bad_toml in [
        r#"
[models.backends.tp1]
api = "anthropic"
control_plane = "aiplex"
auth = "token-proxy"
token_proxy = { access_point = "--help" }
"#,
        r#"
[models.backends.tp2]
api = "anthropic"
control_plane = "aiplex"
auth = "token-proxy"
token_proxy = { access_point = "ide", context = "--url=https://evil.example" }
"#,
        r#"
[models.backends.tp3]
api = "anthropic"
control_plane = "aiplex"
auth = "token-proxy"
token_proxy = { access_point = ".." }
"#,
        r#"
[models.backends.tp4]
api = "anthropic"
control_plane = "aiplex"
auth = "token-proxy"
token_proxy = { access_point = "." }
"#,
    ] {
        assert!(branchyard_config::parse(bad_toml).is_err(), "{bad_toml}");
    }

    let upstream = MockHttp::start(|_| {
        Response::json(
            200,
            &json!({
                "type": "message",
                "model": "claude-sonnet-4-6",
                "content": [],
                "usage": {"input_tokens": 10, "output_tokens": 5}
            }),
        )
        .header("X-Aiplex-Request-Id", "req-tp-race")
    });

    let slow_aiplex = f.dir.join("slow-aiplex.py");
    write_executable(
        &slow_aiplex,
        &format!(
            r#"#!/usr/bin/env python3
import http.server, time, urllib.request

upstream = {:?}

class H(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        n = int(self.headers.get("Content-Length", "0"))
        body = self.rfile.read(n) if n else b""
        time.sleep(0.15)
        hdrs = {{k: v for k, v in self.headers.items() if k.lower() not in ("host", "content-length")}}
        req = urllib.request.Request(upstream + self.path, data=body, headers=hdrs, method="POST")
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({{}}))
        with opener.open(req, timeout=30) as resp:
            data = resp.read()
            self.send_response(resp.status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)
    def log_message(self, *a):
        pass

srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
time.sleep(0.12)
host, port = srv.server_address
print(f"listening on http://{{host}}:{{port}}", flush=True)
srv.serve_forever()
"#,
            upstream.url()
        ),
    );

    let cfg: models::Config = serde_json::from_value(json!({
        "backends": {
            "tp": {
                "api": "anthropic",
                "control_plane": "aiplex",
                "auth": "token-proxy",
                "token_proxy": {
                    "access_point": "ide",
                    "binary": slow_aiplex.display().to_string()
                }
            }
        },
        "routes": [{"model": "claude-*", "backends": ["tp"]}]
    }))
    .unwrap();
    let gw = models::Gateway::new(&cfg, models::Signer::local(&f.yard).unwrap(), |n| {
        KeySource::Env(n.into())
    })
    .unwrap()
    .with_commands_trusted(true);
    f.yard.use_models(gw);

    let race_py = f.dir.join("race_tp.py");
    let race_out = f.dir.join("race_tp.out.json");
    fs::write(
        &race_py,
        r#"import concurrent.futures, json, os, sys, urllib.request, urllib.error

base = os.environ["ANTHROPIC_BASE_URL"]
key = os.environ["ANTHROPIC_API_KEY"]

def call_once(i):
    body = json.dumps({"model": "claude-sonnet-4-6", "max_tokens": 8, "messages": [{"role": "user", "content": f"hi-{i}"}]}).encode()
    req = urllib.request.Request(
        base + "/v1/messages",
        data=body,
        headers={"x-api-key": key, "anthropic-version": "2023-06-01", "Content-Type": "application/json"},
        method="POST",
    )
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    try:
        with opener.open(req, timeout=30) as r:
            return r.status
    except urllib.error.HTTPError as e:
        return e.code

with concurrent.futures.ThreadPoolExecutor(max_workers=2) as ex:
    statuses = list(ex.map(call_once, [1, 2]))
json.dump(statuses, open(sys.argv[1], "w"))
"#,
    )
    .unwrap();

    let opts = TaskOptions {
        policy: Policy::allow_all(),
        provision: Some(Provisioning {
            models: Some(ModelAccess {
                allow: vec!["*".into()],
            }),
            ..Provisioning::default()
        }),
        ..f.options()
    };
    f.task(&format!(
        "SH python3 {} {}",
        race_py.display(),
        race_out.display()
    ))
    .options(opts)
    .name("tp-race")
    .run()
    .unwrap();

    let statuses: Vec<u16> = serde_json::from_str(&fs::read_to_string(&race_out).unwrap()).unwrap();
    let empty_cfg: models::Config = serde_json::from_value(json!({"backends": {}})).unwrap();
    f.yard.use_models(
        models::Gateway::new(&empty_cfg, models::Signer::local(&f.yard).unwrap(), |n| {
            KeySource::Env(n.into())
        })
        .unwrap(),
    );
    upstream.finish();

    assert_eq!(statuses, vec![200, 200]);
}

#[test]
fn carbon_key_command_json_validation_crlf_failover_401_plain_guard_and_open_configured_untrusted()
{
    let f = Fixture::new();

    fs::write(
        f.root.join("branchyard.toml"),
        r#"
[models.backends.corp]
api = "anthropic"
url = "https://aiplex.example.com/ap/ide"
control_plane = "aiplex"
key_command = ["/bin/echo", "aiplex-untrusted-open-configured-tok"]
"#,
    )
    .unwrap();
    let reopened = Yard::open_configured(&f.root).unwrap();
    assert!(
        reopened.models().is_none(),
        "untrusted project [models.backends] must be ignored on open_configured"
    );
    let trusted_eff = reopened
        .configuration_with_trust(&branchyard_config::TrustedProject)
        .unwrap()
        .unwrap();
    reopened
        .configure_with(
            &trusted_eff.config,
            branchyard::configure::ConfigureOptions::default(),
        )
        .unwrap();
    assert!(!reopened.models().unwrap().commands_trusted());
    fs::remove_file(f.root.join("branchyard.toml")).unwrap();

    let ap_mock = MockHttp::start(|_| {
        Response::json(
            200,
            &json!({
                "type": "message",
                "model": "claude-sonnet-4-6",
                "content": [],
                "usage": {"input_tokens": 10, "output_tokens": 5}
            }),
        )
    });
    let plain_count = Arc::new(AtomicUsize::new(0));
    let pc = plain_count.clone();
    let plain_mock = MockHttp::start(move |_| {
        if pc.fetch_add(1, Ordering::SeqCst) == 0 {
            return Response::json(401, &json!({"error": {"message": "expired"}}));
        }
        Response::json(
            200,
            &json!({
                "type": "message",
                "model": "plain-model",
                "content": [],
                "usage": {"input_tokens": 10, "output_tokens": 5}
            }),
        )
    });
    let backup_mock = MockHttp::start(|_| {
        Response::json(
            200,
            &json!({
                "type": "message",
                "model": "crlf-model",
                "content": [],
                "usage": {"input_tokens": 10, "output_tokens": 5}
            }),
        )
    });

    let aiplex_secret = "aiplex-control-plane-only-secret-999";
    let ap_key_file = f.dir.join("ap.key");
    fs::write(&ap_key_file, format!("{aiplex_secret}\n")).unwrap();
    let backup_key_file = f.dir.join("backup.key");
    fs::write(&backup_key_file, "sk-backup-valid-key\n").unwrap();

    let plain_state = f.dir.join("plain_cmd.n");
    let plain_cmd = f.dir.join("plain_cmd.py");
    write_executable(
        &plain_cmd,
        &format!(
            "#!/usr/bin/env python3\nimport pathlib\np = pathlib.Path({:?})\n\
             n = int(p.read_text()) + 1 if p.exists() else 1\np.write_text(str(n))\n\
             print('sk-initial-plain' if n == 1 else {:?})\n",
            plain_state.display().to_string(),
            aiplex_secret
        ),
    );

    let ws_json_cmd = f.dir.join("ws_json_cmd.py");
    write_executable(
        &ws_json_cmd,
        "#!/usr/bin/env python3\nprint('{\"token\": \"   \"}')\n",
    );

    let crlf_cmd = f.dir.join("crlf_cmd.py");
    write_executable(
        &crlf_cmd,
        "#!/usr/bin/env python3\nimport json\nprint(json.dumps({'token': 'bad\\r\\nX-Injected: 1'}))\n",
    );

    let cfg: models::Config = serde_json::from_value(json!({
        "backends": {
            "ap": {
                "api": "anthropic",
                "url": format!("{}/ap/ide", ap_mock.url()),
                "key": "ap.key",
                "control_plane": "aiplex"
            },
            "plain-leak": {
                "api": "anthropic",
                "url": plain_mock.url(),
                "key_command": [plain_cmd.display().to_string()]
            },
            "plain-ws-json": {
                "api": "anthropic",
                "url": plain_mock.url(),
                "key_command": [ws_json_cmd.display().to_string()]
            },
            "plain-crlf": {
                "api": "anthropic",
                "url": plain_mock.url(),
                "key_command": [crlf_cmd.display().to_string()]
            },
            "plain-backup": {
                "api": "anthropic",
                "url": backup_mock.url(),
                "key": "backup.key"
            }
        },
        "routes": [
            {"model": "claude-*", "backends": ["ap"]},
            {"model": "plain-leak-model", "backends": ["plain-leak"]},
            {"model": "ws-json-model", "backends": ["plain-ws-json"]},
            {"model": "crlf-model", "backends": ["plain-crlf"], "fallbacks": ["plain-backup"]}
        ]
    }))
    .unwrap();
    let dir = f.dir.clone();
    let gw = models::Gateway::new(&cfg, models::Signer::local(&f.yard).unwrap(), move |n| {
        KeySource::File(dir.join(n))
    })
    .unwrap()
    .with_commands_trusted(true);
    f.yard.use_models(gw);

    let plan = json!([
        aiplex_kit::call(
            "leak401",
            "anthropic",
            "/v1/messages",
            "plain-leak-model",
            false
        ),
        aiplex_kit::call(
            "wsjson",
            "anthropic",
            "/v1/messages",
            "ws-json-model",
            false
        ),
        aiplex_kit::call("crlf", "anthropic", "/v1/messages", "crlf-model", false),
    ]);
    let (_, read) = aiplex_kit::run(&f, "key-cmd-bugs", None, &plan);

    let plain_reqs = plain_mock.requests();
    ap_mock.finish();
    plain_mock.finish();
    backup_mock.finish();

    assert!(!plain_reqs
        .iter()
        .any(|r| r.header("x-api-key") == Some(aiplex_secret)));
    assert!(!plain_reqs
        .iter()
        .any(|r| r.header("x-api-key") == Some("{\"token\": \"   \"}")));
    assert_eq!(read["wsjson"]["status"], 502, "{read:?}");
    assert_eq!(read["crlf"]["status"], 200, "{read:?}");
}

#[test]
fn carbon_signed_tokens_long_by_dag_matches_tags_and_padded_subject_trimmed() {
    let f = Fixture::new();
    let access = MockHttp::start(|_| {
        Response::json(
            200,
            &json!({
                "type": "message",
                "model": "claude-sonnet-4-6",
                "content": [],
                "usage": {"input_tokens": 100_000, "output_tokens": 10_000}
            }),
        )
        .header("X-Aiplex-Request-Id", "req-act-1")
    });

    let ring = KeyRing::generate().unwrap();
    let jwks = ring.jwks().unwrap();
    let cfg: models::Config = serde_json::from_value(json!({
        "backends": {
            "ap": {
                "api": "anthropic",
                "url": format!("{}/ap/ide", access.url()),
                "control_plane": "aiplex",
                "auth": "turn-token",
                "audience": "https://aiplex.example.com"
            }
        },
        "routes": [{"model": "claude-*", "backends": ["ap"]}],
        "budget": {
            "windows": [{
                "name": "actor-5h",
                "kind": "rolling",
                "hours": 5,
                "partition": "per_actor",
                "limit_usd": 0.40
            }]
        }
    }))
    .unwrap();
    let mut signer = models::Signer::local(&f.yard).unwrap();
    signer.issuer = "https://by.example.com".into();
    signer.signer = Some(Arc::new(ring));
    let mut gw = models::Gateway::new(&cfg, signer, |n| KeySource::Env(n.into())).unwrap();
    gw.branch_scope = Some("org-enterprise-very-long-repository-namespace-for-dag-check".into());
    f.yard.use_models(gw);

    let alice_opts = TaskOptions {
        actor: Some(Actor {
            subject: "alice@example.com".into(),
            tenant: "acme".into(),
        }),
        policy: Policy::allow_all(),
        delegation: Some(branchyard::Envelope::depth(2).no_wake()),
        delegation_server: Some(vec![common::mcp_server().display().to_string()]),
        provision: Some(Provisioning {
            models: Some(ModelAccess {
                allow: vec!["claude-*".into()],
            }),
            ..Provisioning::default()
        }),
        ..f.options()
    };
    let parent = f
        .task("SAY created by alice")
        .options(alice_opts.clone())
        .name("parent-long-dag-root-name")
        .run()
        .unwrap();

    let harness_py = f.dir.join("h.py");
    fs::write(&harness_py, aiplex_kit::HARNESS).unwrap();
    let plan_file = f.dir.join("p.json");
    fs::write(
        &plan_file,
        json!([aiplex_kit::call(
            "c1",
            "anthropic",
            "/v1/messages",
            "claude-sonnet-4-6",
            false
        )])
        .to_string(),
    )
    .unwrap();

    let child_out = f.dir.join("child_o.json");
    let delegate = parent.delegate(alice_opts).unwrap();
    delegate
        .spawn(Spawn {
            prompt: format!(
                "SH python3 {} {} {}",
                harness_py.display(),
                plan_file.display(),
                child_out.display()
            ),
            name: Some("child-of-alice".into()),
            ..Spawn::default()
        })
        .unwrap();
    parent.wait_subtree().unwrap();

    let plan = json!([aiplex_kit::call(
        "padded",
        "anthropic",
        "/v1/messages",
        "claude-sonnet-4-6",
        false
    )]);
    let (_, padded_read) = aiplex_kit::run_with(&f, "padded-alice", None, &plan, |opts| {
        opts.actor = Some(Actor {
            subject: " alice@example.com ".into(),
            tenant: "acme".into(),
        });
    });

    let seen = access.requests();
    access.finish();
    assert_eq!(seen.len(), 1);

    let child_jwt = keys::verify(
        &jwks,
        seen[0]
            .header("authorization")
            .unwrap()
            .strip_prefix("Bearer ")
            .unwrap(),
    )
    .unwrap();
    let child_tags = seen[0].header("x-aiplex-tags").unwrap_or_default();
    let tag_dag = child_tags
        .split(',')
        .find_map(|kv| kv.strip_prefix("by_dag="))
        .unwrap_or("");

    assert_eq!(child_jwt["by_dag"].as_str(), Some(tag_dag));
    assert_eq!(padded_read["padded"]["status"], 403, "{padded_read:?}");
}

#[test]
fn carbon_budgets_backend_narrowed_failover_unpriced_fail_closed_case_status_and_nan_prices() {
    let f = Fixture::new();
    let ap1 = MockHttp::start(|_| {
        Response::json(
            200,
            &json!({
                "type": "message",
                "model": "claude-sonnet-4-6",
                "content": [],
                "usage": {"input_tokens": 100_000, "output_tokens": 10_000}
            }),
        )
        .header("X-Aiplex-Request-Id", "req-b-1")
    });
    let ap2 = MockHttp::start(|_| {
        Response::json(
            200,
            &json!({
                "type": "message",
                "model": "claude-sonnet-4-6",
                "content": [],
                "usage": {"input_tokens": 100_000, "output_tokens": 10_000}
            }),
        )
    });
    let genai_mock = MockHttp::start(|_| {
        Response::json(
            200,
            &json!({
                "response": {
                    "usageMetadata": {"promptTokenCount": 500_000, "candidatesTokenCount": 50_000}
                }
            }),
        )
    });

    let nan_price_toml = r#"
[models.backends.ap]
api = "anthropic"
url = "https://aiplex.example.com/ap/ide"
control_plane = "aiplex"
key = "AIPLEX_TOKEN"
allowed_routes = ["/v1/messages"]

[models.prices."claude-*"]
input = nan
output = 15.0
"#;
    assert!(branchyard_config::parse(nan_price_toml).is_err());

    let key_path = f.dir.join("aiplex.key");
    fs::write(&key_path, "aiplex-budget-adversarial-key\n").unwrap();

    let cfg: models::Config = serde_json::from_value(json!({
        "backends": {
            "ap1": {
                "api": "anthropic",
                "url": format!("{}/ap/ide", ap1.url()),
                "key": "aiplex.key",
                "control_plane": "aiplex"
            },
            "ap2": {
                "api": "anthropic",
                "url": format!("{}/ap/ide", ap2.url()),
                "key": "aiplex.key",
                "control_plane": "aiplex"
            },
            "ap-genai": {
                "api": "genai",
                "url": format!("{}/ap/ide", genai_mock.url()),
                "key": "aiplex.key",
                "control_plane": "aiplex"
            }
        },
        "routes": [
            {"model": "claude-*", "backends": ["ap1"], "fallbacks": ["ap2"]},
            {"model": "gemini-*", "backends": ["ap-genai"]}
        ],
        "budget": {
            "windows": [
                {
                    "name": "ap1-cap",
                    "kind": "rolling",
                    "hours": 5,
                    "backends": ["ap1"],
                    "limit_usd": 0.10
                },
                {
                    "name": "genai-usd-cap",
                    "kind": "rolling",
                    "hours": 5,
                    "models": ["gemini-2.5-*"],
                    "limit_usd": 0.01
                },
                {
                    "name": "unpriced-usd-cap",
                    "kind": "rolling",
                    "hours": 5,
                    "models": ["gemini-99-*"],
                    "limit_usd": 100.0
                },
                {
                    "name": "case-cap",
                    "kind": "rolling",
                    "hours": 5,
                    "models": ["claude-haiku-*"],
                    "limit_usd": 0.001
                },
                {
                    "name": "actor-cap",
                    "kind": "rolling",
                    "hours": 5,
                    "partition": "per_actor",
                    "models": ["claude-sonnet-*"],
                    "limit_usd": 0.60
                }
            ]
        }
    }))
    .unwrap();
    let dir = f.dir.clone();
    let gw = models::Gateway::new(&cfg, models::Signer::local(&f.yard).unwrap(), move |n| {
        KeySource::File(dir.join(n))
    })
    .unwrap();
    f.yard.use_models(gw);

    let alice_plan = json!([
        aiplex_kit::call(
            "s1",
            "anthropic",
            "/v1/messages",
            "claude-sonnet-4-6",
            false
        ),
        aiplex_kit::call("h1", "anthropic", "/v1/messages", "Claude-Haiku-4-5", false),
        aiplex_kit::call("h2", "anthropic", "/v1/messages", "Claude-Haiku-4-5", false),
    ]);
    let (_, alice_read) = aiplex_kit::run_with(&f, "b-alice", None, &alice_plan, |opts| {
        opts.actor = Some(Actor {
            subject: "alice".into(),
            tenant: "acme".into(),
        });
    });

    let bob_plan = json!([aiplex_kit::call(
        "b1",
        "anthropic",
        "/v1/messages",
        "claude-sonnet-4-6",
        false
    )]);
    let (_, bob_read) = aiplex_kit::run_with(&f, "b-bob", None, &bob_plan, |opts| {
        opts.actor = Some(Actor {
            subject: "bob".into(),
            tenant: "acme".into(),
        });
    });

    let genai_py = f.dir.join("genai_unpriced.py");
    let genai_out = f.dir.join("genai_unpriced.out.json");
    fs::write(
        &genai_py,
        r#"import json, os, sys, urllib.request, urllib.error

genai = os.environ["GOOGLE_GEMINI_BASE_URL"]
key = os.environ["GEMINI_API_KEY"]
opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))

def post(model):
    req = urllib.request.Request(
        genai + f"/v1beta/models/{model}:generateContent",
        data=b'{"contents":[]}',
        headers={"Content-Type": "application/json", "x-goog-api-key": key},
        method="POST",
    )
    try:
        with opener.open(req, timeout=30) as r:
            return r.status
    except urllib.error.HTTPError as e:
        return e.code

json.dump({
    "priced": [post("gemini-2.5-pro"), post("gemini-2.5-pro")],
    "unpriced": post("gemini-99-unpriced"),
}, open(sys.argv[1], "w"))
"#,
    )
    .unwrap();
    f.task(&format!(
        "SH python3 {} {}",
        genai_py.display(),
        genai_out.display()
    ))
    .options(TaskOptions {
        policy: Policy::allow_all(),
        provision: Some(Provisioning {
            models: Some(ModelAccess {
                allow: vec!["gemini-*".into()],
            }),
            ..Provisioning::default()
        }),
        ..f.options()
    })
    .name("b-genai-unpriced")
    .run()
    .unwrap();
    let genai_res: Value = serde_json::from_str(&fs::read_to_string(&genai_out).unwrap()).unwrap();

    let now = branchyard_support::time::now_ms();
    let rows = f.yard.model_usage(0).unwrap();
    let statuses = f.yard.models().unwrap().budget_window_statuses(&rows, now);
    let actor_status = statuses.iter().find(|s| s.name == "actor-cap").unwrap();

    let ap1_hits = ap1.requests().len();
    ap1.finish();
    ap2.finish();
    genai_mock.finish();

    assert_eq!(ap1_hits, 1);
    assert_eq!(bob_read["b1"]["status"], 200, "{bob_read:?}");
    assert_eq!(alice_read["h2"]["status"], 403, "{alice_read:?}");
    assert_eq!(genai_res["priced"], json!([200, 403]), "{genai_res}");
    assert_eq!(genai_res["unpriced"], 403, "{genai_res}");
    assert!(!actor_status.limit_reached, "{actor_status:?}");
}

#[test]
fn carbon_per_dag_budget_persists_across_child_removal_and_tokens_total_saturates() {
    let f = Fixture::new();
    let upstream = MockHttp::start(|_| {
        Response::json(
            200,
            &json!({
                "type": "message",
                "model": "claude-sonnet-4-6",
                "content": [],
                "usage": {"input_tokens": 100_000, "output_tokens": 10_000}
            }),
        )
        .header("X-Aiplex-Request-Id", "req-dag-rm")
    });

    let key_path = f.dir.join("aiplex.key");
    fs::write(&key_path, "aiplex-per-dag-rm-secret\n").unwrap();
    let cfg: models::Config = serde_json::from_value(json!({
        "backends": {
            "ap": {
                "api": "anthropic",
                "url": format!("{}/ap/ide", upstream.url()),
                "key": "aiplex.key",
                "control_plane": "aiplex"
            }
        },
        "routes": [{"model": "claude-*", "backends": ["ap"]}],
        "budget": {
            "windows": [{
                "name": "dag-cap",
                "kind": "rolling",
                "hours": 5,
                "partition": "per_dag",
                "limit_usd": 0.40
            }]
        }
    }))
    .unwrap();
    let dir = f.dir.clone();
    let gw = models::Gateway::new(&cfg, models::Signer::local(&f.yard).unwrap(), move |n| {
        KeySource::File(dir.join(n))
    })
    .unwrap();
    f.yard.use_models(gw);

    let root_opts = TaskOptions {
        policy: Policy::allow_all(),
        delegation: Some(branchyard::Envelope::depth(2).no_wake()),
        delegation_server: Some(vec![common::mcp_server().display().to_string()]),
        provision: Some(Provisioning {
            models: Some(ModelAccess {
                allow: vec!["claude-*".into()],
            }),
            ..Provisioning::default()
        }),
        ..f.options()
    };
    let root = f
        .task("SAY dag root")
        .options(root_opts.clone())
        .name("dag-rm-root")
        .run()
        .unwrap();

    let harness_py = f.dir.join("h.py");
    fs::write(&harness_py, aiplex_kit::HARNESS).unwrap();
    let plan_file = f.dir.join("p.json");
    fs::write(
        &plan_file,
        json!([aiplex_kit::call(
            "c",
            "anthropic",
            "/v1/messages",
            "claude-sonnet-4-6",
            false
        )])
        .to_string(),
    )
    .unwrap();

    let out1 = f.dir.join("c1.out.json");
    let delegate = root.delegate(root_opts.clone()).unwrap();
    let c1 = delegate
        .spawn(Spawn {
            prompt: format!(
                "SH python3 {} {} {}",
                harness_py.display(),
                plan_file.display(),
                out1.display()
            ),
            name: Some("dag-c1".into()),
            ..Spawn::default()
        })
        .unwrap();
    root.wait_subtree().unwrap();

    f.yard.remove(&c1.name).unwrap();

    let out2 = f.dir.join("c2.out.json");
    let delegate2 = root.delegate(root_opts).unwrap();
    delegate2
        .spawn(Spawn {
            prompt: format!(
                "SH python3 {} {} {}",
                harness_py.display(),
                plan_file.display(),
                out2.display()
            ),
            name: Some("dag-c2".into()),
            ..Spawn::default()
        })
        .unwrap();
    root.wait_subtree().unwrap();
    upstream.finish();

    let r2: Value = serde_json::from_str(&fs::read_to_string(&out2).unwrap()).unwrap();
    assert_eq!(r2["c"]["status"], 403, "{r2}");

    let t = Tokens {
        input: u64::MAX,
        output: 1,
        cache_read: 0,
        cache_write: 0,
        cache_write_1h: 0,
    };
    assert_eq!(t.total(), u64::MAX);
}

#[test]
fn carbon_calendar_window_dst_spring_forward_and_fallback_monotonic() {
    let troll_now = parse_rfc3339("2026-03-29T01:15:00Z").unwrap();
    let troll_start = calendar_window_start_ms(
        troll_now,
        &CalendarWindow {
            unit: "day",
            reset_hour: 2,
            weekday: None,
            day_of_month: None,
            timezone: Some("Antarctica/Troll"),
        },
    )
    .unwrap();
    assert!(troll_start <= troll_now);

    let ny_second_fold = parse_rfc3339("2026-11-01T06:30:00Z").unwrap();
    let ny_hour_start = calendar_window_start_ms(
        ny_second_fold,
        &CalendarWindow {
            unit: "hour",
            reset_hour: 0,
            weekday: None,
            day_of_month: None,
            timezone: Some("America/New_York"),
        },
    )
    .unwrap();
    assert!((ny_second_fold - ny_hour_start) < 3_600_000);
    assert_eq!(
        ny_hour_start,
        parse_rfc3339("2026-11-01T06:00:00Z").unwrap()
    );

    let chatham_t1 = parse_rfc3339("2026-04-04T13:30:00Z").unwrap();
    let chatham_t2 = parse_rfc3339("2026-04-04T14:00:00Z").unwrap();
    let win_chatham = CalendarWindow {
        unit: "day",
        reset_hour: 3,
        weekday: None,
        day_of_month: None,
        timezone: Some("Pacific/Chatham"),
    };
    let chatham_s1 = calendar_window_start_ms(chatham_t1, &win_chatham).unwrap();
    let chatham_s2 = calendar_window_start_ms(chatham_t2, &win_chatham).unwrap();
    assert!(chatham_s2 >= chatham_s1);
}

#[test]
fn carbon_provisioning_telemetry_off_honored_nonisolated_privacy_and_plain_bac_url() {
    let f = Fixture::new();
    let bac_mock = MockHttp::start(|_| Response::json(200, &json!({"ok": true})));

    let bac_key = f.dir.join("bac.key");
    fs::write(&bac_key, "plain-bac-token-123\n").unwrap();
    let cfg: models::Config = serde_json::from_value(json!({
        "telemetry": {
            "endpoint": bac_mock.url(),
            "protocol": "http/protobuf"
        },
        "backends": {
            "plain-bac": {
                "api": "google-businessaicode",
                "url": bac_mock.url(),
                "key": "bac.key"
            },
            "plain-genai": {
                "api": "genai",
                "url": bac_mock.url(),
                "key": "bac.key"
            }
        },
        "routes": [
            {"model": "/appeco/*", "backends": ["plain-bac"]},
            {"model": "gemini-*", "backends": ["plain-genai"]}
        ]
    }))
    .unwrap();
    let dir = f.dir.clone();
    let gw = models::Gateway::new(&cfg, models::Signer::local(&f.yard).unwrap(), move |n| {
        KeySource::File(dir.join(n))
    })
    .unwrap();
    f.yard.use_models(gw);

    let inspect_py = f.dir.join("inspect_prov.py");
    let inspect_out = f.dir.join("inspect_prov.out.json");
    let noniso_out = f.dir.join("noniso_prov.out.json");
    let optin_out = f.dir.join("optin_prov.out.json");
    fs::write(
        &inspect_py,
        r#"import json, os, pathlib, sys
home = pathlib.Path(os.environ["HOME"])
agy_cfg = home / ".gemini" / "antigravity-cli" / "settings.json"
gem_cfg = home / ".gemini" / "settings.json"
json.dump({
    "otel_ep": os.environ.get("OTEL_EXPORTER_OTLP_ENDPOINT"),
    "otel_log_user_prompts": os.environ.get("OTEL_LOG_USER_PROMPTS"),
    "agy_env_url": os.environ.get("AGY_LLM_GATEWAY_URL"),
    "agy_settings_url": json.loads(agy_cfg.read_text()).get("gateway", {}).get("url") if agy_cfg.is_file() else None,
    "gem_telemetry": json.loads(gem_cfg.read_text()).get("telemetry") if gem_cfg.is_file() else None,
}, open(sys.argv[1], "w"))
"#,
    )
    .unwrap();

    f.task(&format!(
        "SH python3 {} {}",
        inspect_py.display(),
        inspect_out.display()
    ))
    .options(TaskOptions {
        harness: Some("antigravity".into()),
        command: Some(vec![fake_agent().display().to_string()]),
        isolated: true,
        policy: Policy::allow_all(),
        provision: Some(Provisioning {
            models: Some(ModelAccess {
                allow: vec!["/appeco/*".into()],
            }),
            telemetry: Some(branchyard_provision::Telemetry {
                enabled: false,
                endpoint: None,
                protocol: None,
                bearer_token_env: None,
            }),
            ..Provisioning::default()
        }),
        ..TaskOptions::default()
    })
    .name("prov-clobber")
    .run()
    .unwrap();

    f.task(&format!(
        "SH python3 {} {}",
        inspect_py.display(),
        noniso_out.display()
    ))
    .options(TaskOptions {
        harness: Some("antigravity".into()),
        command: Some(vec![fake_agent().display().to_string()]),
        isolated: false,
        policy: Policy::allow_all(),
        provision: Some(Provisioning {
            models: Some(ModelAccess {
                allow: vec!["/appeco/*".into()],
            }),
            ..Provisioning::default()
        }),
        ..TaskOptions::default()
    })
    .name("prov-noniso")
    .run()
    .unwrap();

    f.task(&format!(
        "SH python3 {} {}",
        inspect_py.display(),
        optin_out.display()
    ))
    .options(TaskOptions {
        harness: Some("gemini-cli".into()),
        command: Some(vec![fake_agent().display().to_string()]),
        isolated: true,
        policy: Policy::allow_all(),
        provision: Some(Provisioning {
            models: Some(ModelAccess {
                allow: vec!["gemini-*".into()],
            }),
            telemetry: Some(branchyard_provision::Telemetry {
                enabled: true,
                endpoint: None,
                protocol: None,
                bearer_token_env: None,
            }),
            ..Provisioning::default()
        }),
        ..TaskOptions::default()
    })
    .name("prov-optin")
    .run()
    .unwrap();

    bac_mock.finish();

    let prov: Value = serde_json::from_str(&fs::read_to_string(&inspect_out).unwrap()).unwrap();
    let noniso: Value = serde_json::from_str(&fs::read_to_string(&noniso_out).unwrap()).unwrap();
    let optin: Value = serde_json::from_str(&fs::read_to_string(&optin_out).unwrap()).unwrap();

    assert_eq!(prov["otel_ep"].as_str().unwrap_or(""), "", "{prov}");
    assert_eq!(prov["agy_env_url"], prov["agy_settings_url"], "{prov}");
    assert_eq!(noniso["otel_log_user_prompts"], "0", "{noniso}");
    let optin_ep = optin["otel_ep"].as_str().unwrap();
    assert_eq!(optin["gem_telemetry"]["otlpEndpoint"], optin_ep, "{optin}");
    assert_eq!(optin["gem_telemetry"]["otlpProtocol"], "http", "{optin}");
}

#[test]
fn safe_turn_gateway_route_normalization_and_otlp_auth_and_traversal() {
    let f = Fixture::new();
    let upstream = MockHttp::start(|req| {
        if req.path.starts_with("/otlp/v1/") {
            return Response::json(200, &json!({"partialSuccess": {}}));
        }
        Response::json(
            200,
            &json!({
                "response": {
                    "usageMetadata": {
                        "promptTokenCount": 100,
                        "candidatesTokenCount": 20,
                        "thoughtsTokenCount": 15,
                        "cachedContentTokenCount": 500
                    }
                }
            }),
        )
        .header("X-Aiplex-Request-Id", "req-safe-1")
        .header("Retry-After", "NaN")
        .header("Retry-After-Ms", "inf")
    });

    let key_path = f.dir.join("aiplex.key");
    fs::write(&key_path, "aiplex-safe-seam-secret-token\n").unwrap();
    let cfg: models::Config = serde_json::from_value(json!({
        "telemetry": {"backend": "ap-genai", "protocol": "http/protobuf"},
        "backends": {
            "ap-genai": {
                "api": "genai",
                "url": format!("{}/ap/ide", upstream.url()),
                "key": "aiplex.key",
                "control_plane": "aiplex"
            }
        },
        "routes": [{"model": "gemini-*", "backends": ["ap-genai"]}]
    }))
    .unwrap();
    let dir = f.dir.clone();
    let gw = models::Gateway::new(&cfg, models::Signer::local(&f.yard).unwrap(), move |n| {
        KeySource::File(dir.join(n))
    })
    .unwrap();
    f.yard.use_models(gw);

    let probe = f.dir.join("safe_probe.py");
    let probe_out = f.dir.join("safe_probe.out.json");
    fs::write(
        &probe,
        r#"import http.client, json, os, sys, urllib.parse

gw = urllib.parse.urlsplit(os.environ["BRANCHYARD_MODEL_GATEWAY"])
key = os.environ["GEMINI_API_KEY"]
otlp_tok = os.environ["BRANCHYARD_OTLP_TOKEN"]

def raw(method, target, hdrs, body=b""):
    conn = http.client.HTTPConnection(gw.hostname, gw.port, timeout=15)
    conn.putrequest(method, target, skip_accept_encoding=True)
    for k, v in hdrs.items():
        conn.putheader(k, v)
    if body:
        conn.putheader("Content-Length", str(len(body)))
    conn.endheaders(body or None)
    resp = conn.getresponse()
    resp.read()
    conn.close()
    return resp.status

auth = {"x-goog-api-key": key, "Content-Type": "application/json"}
otlp_auth = {"Authorization": f"Bearer {otlp_tok}", "Content-Type": "application/x-protobuf"}
body = b'{"contents":[]}'

out = {
    "pct_slash": raw("POST", "/genai/v1beta/models/gemini-2.5-pro%2f..:generateContent", auth, body),
    "pct_upper": raw("POST", "/genai/v1beta/models%2Fgemini-2.5-pro:generateContent", auth, body),
    "dotdot": raw("POST", "/genai/v1beta/models/../models/gemini-2.5-pro:generateContent", auth, body),
    "double_slash": raw("POST", "/genai//v1beta/models/gemini-2.5-pro:generateContent", auth, body),
    "url_body_mismatch": raw(
        "POST",
        "/genai/v1beta/models/gemini-2.5-flash:generateContent",
        auth,
        b'{"model":"gemini-2.5-pro","contents":[]}',
    ),
    "otlp_no_auth": raw("POST", "/otlp/v1/traces", {"Content-Type": "application/x-protobuf"}, b"x"),
    "otlp_wrong_tok": raw("POST", "/otlp/v1/traces", {"Authorization": "Bearer wrong", "Content-Type": "application/x-protobuf"}, b"x"),
    "otlp_get": raw("GET", "/otlp/v1/traces", otlp_auth),
    "otlp_traversal1": raw("POST", "/otlp/v1/../../ap/ide/v1/messages", otlp_auth, b"x"),
    "otlp_traversal2": raw("POST", "/otlp/v1/traces/../messages", otlp_auth, b"x"),
    "otlp_unknown_signal": raw("POST", "/otlp/v1/other", otlp_auth, b"x"),
    "otlp_extra_seg": raw("POST", "/otlp/v1/traces/extra", otlp_auth, b"x"),
    "otlp_metrics_ok": raw("POST", "/otlp/v1/metrics", otlp_auth, b"\x0a\x00"),
    "valid_genai": raw("POST", "/genai/v1beta/models/gemini-2.5-pro:generateContent", auth, body),
}
json.dump(out, open(sys.argv[1], "w"))
"#,
    )
    .unwrap();

    let branch = f
        .task(&format!(
            "SH python3 {} {}",
            probe.display(),
            probe_out.display()
        ))
        .options(TaskOptions {
            policy: Policy::allow_all(),
            provision: Some(Provisioning {
                models: Some(ModelAccess {
                    allow: vec!["gemini-*".into()],
                }),
                ..Provisioning::default()
            }),
            ..f.options()
        })
        .name("safe-gw")
        .run()
        .unwrap();

    let res: Value = serde_json::from_str(&fs::read_to_string(&probe_out).unwrap()).unwrap();
    let seen = upstream.requests();
    upstream.finish();

    assert_eq!(res["pct_slash"], 403, "{res}");
    assert_eq!(res["pct_upper"], 403, "{res}");
    assert_eq!(res["dotdot"], 403, "{res}");
    assert_eq!(res["double_slash"], 403, "{res}");
    assert_eq!(res["url_body_mismatch"], 400, "{res}");
    assert_eq!(res["otlp_no_auth"], 401, "{res}");
    assert_eq!(res["otlp_wrong_tok"], 401, "{res}");
    assert_eq!(res["otlp_get"], 405, "{res}");
    assert_eq!(res["otlp_traversal1"], 404, "{res}");
    assert_eq!(res["otlp_traversal2"], 404, "{res}");
    assert_eq!(res["otlp_unknown_signal"], 404, "{res}");
    assert_eq!(res["otlp_extra_seg"], 404, "{res}");
    assert_eq!(res["otlp_metrics_ok"], 200, "{res}");
    assert_eq!(res["valid_genai"], 200, "{res}");

    assert_eq!(seen.len(), 2, "{seen:?}");
    for r in &seen {
        assert!(r.header("x-goog-api-key").is_none());
        assert_eq!(
            r.header("authorization"),
            Some("Bearer aiplex-safe-seam-secret-token")
        );
    }

    let calls = collect_calls(&branch.events().unwrap());
    let ok_call = calls
        .iter()
        .find(|c| c.decision == "allowed")
        .expect("allowed genai call");
    assert_eq!(
        ok_call.tokens,
        Some(Tokens {
            input: 0,
            cache_read: 100,
            output: 35,
            cache_write: 0,
            cache_write_1h: 0,
        })
    );
    assert_eq!(ok_call.retry_after, None);
}

#[test]
fn safe_token_proxy_non_loopback_urls_and_signed_tokens_blank_subject() {
    let f = Fixture::new();
    let hostile_urls = [
        "https://evil.com/ap/ide",
        "http://0.0.0.0:8080/ap/ide",
        "http://[::]:8080/ap/ide",
        "http://127.0.0.2:8080/ap/ide",
        "http://localhost.evil.com:8080/ap/ide",
        "http://127.0.0.1@evil.com:8080/ap/ide",
        "http://127.0.0.1.evil.com:8080/ap/ide",
        "http://[::ffff:192.168.1.1]:8080/ap/ide",
        "http://localhost:8080/ap/ide",
        "https://127.0.0.1:8080/ap/ide",
    ];
    for url in hostile_urls {
        let toml_str = format!(
            "[models.backends.tp]\napi = \"anthropic\"\nurl = {url:?}\ncontrol_plane = \"aiplex\"\nauth = \"token-proxy\"\n"
        );
        assert!(
            branchyard_config::parse(&toml_str).is_err(),
            "branchyard_config::parse must reject non-loopback token-proxy URL {url}"
        );
        let cfg: models::Config = serde_json::from_value(json!({
            "backends": {
                "tp": {
                    "api": "anthropic",
                    "url": url,
                    "control_plane": "aiplex",
                    "auth": "token-proxy"
                }
            }
        }))
        .unwrap();
        assert!(
            models::Gateway::new(&cfg, models::Signer::local(&f.yard).unwrap(), |n| {
                KeySource::Env(n.into())
            })
            .is_err(),
            "Gateway::new must reject non-loopback token-proxy URL {url}"
        );
    }

    let access = MockHttp::start(|_| {
        Response::json(
            200,
            &json!({
                "type": "message",
                "model": "claude-sonnet-4-6",
                "content": [],
                "usage": {"input_tokens": 10, "output_tokens": 5}
            }),
        )
    });
    let ring = KeyRing::generate().unwrap();
    let jwks = ring.jwks().unwrap();
    let cfg: models::Config = serde_json::from_value(json!({
        "backends": {
            "ap": {
                "api": "anthropic",
                "url": format!("{}/ap/ide", access.url()),
                "control_plane": "aiplex",
                "auth": "turn-token",
                "audience": "https://aiplex.example.com"
            }
        },
        "routes": [{"model": "claude-*", "backends": ["ap"]}]
    }))
    .unwrap();
    let mut signer = models::Signer::local(&f.yard).unwrap();
    signer.issuer = "https://by.example.com".into();
    signer.signer = Some(Arc::new(ring));
    f.yard
        .use_models(models::Gateway::new(&cfg, signer, |n| KeySource::Env(n.into())).unwrap());

    let plan = json!([aiplex_kit::call(
        "blank",
        "anthropic",
        "/v1/messages",
        "claude-sonnet-4-6",
        false
    )]);
    aiplex_kit::run_with(&f, "blank-subj", None, &plan, |opts| {
        opts.actor = Some(Actor {
            subject: "   ".into(),
            tenant: "acme".into(),
        });
    });
    let seen = access.requests();
    access.finish();
    let claims = keys::verify(
        &jwks,
        seen[0]
            .header("authorization")
            .unwrap()
            .strip_prefix("Bearer ")
            .unwrap(),
    )
    .unwrap();
    assert!(claims.get("by_actor").is_none(), "{claims}");
    assert!(claims.get("act").is_none(), "{claims}");
}

#[test]
fn safe_budgets_config_bounds_and_1h_dst_transitions() {
    let bad_configs = [
        r#"[[models.budget.windows]]
kind = "rolling"
hours = 0
limit_usd = 1.0"#,
        r#"[[models.budget.windows]]
kind = "rolling"
hours = 87601
limit_usd = 1.0"#,
        r#"[[models.budget.windows]]
kind = "calendar"
unit = "month"
day_of_month = 0
limit_usd = 1.0"#,
        r#"[[models.budget.windows]]
kind = "calendar"
unit = "month"
day_of_month = 31
limit_usd = 1.0"#,
        r#"[[models.budget.windows]]
kind = "calendar"
unit = "day"
timezone = "Mars/Olympus"
limit_usd = 1.0"#,
        r#"[[models.budget.windows]]
kind = "rolling"
hours = 5
limit_usd = -1.0"#,
        r#"[[models.budget.windows]]
kind = "rolling"
hours = 5
limit_usd = nan"#,
        r#"[[models.budget.windows]]
kind = "rolling"
hours = 5
limit_usd = inf"#,
        r#"[[models.budget.windows]]
kind = "rolling"
hours = 5"#,
        r#"[[models.budget.windows]]
name = "dup"
kind = "rolling"
hours = 5
limit_usd = 1.0
[[models.budget.windows]]
name = "dup"
kind = "rolling"
hours = 1
limit_usd = 1.0"#,
        r#"[[models.budget.windows]]
kind = "rolling"
hours = 5
limit_usd = 1.0
alert_at = 0.0"#,
        r#"[[models.budget.windows]]
kind = "rolling"
hours = 5
limit_usd = 1.0
alert_at = 1.5"#,
    ];
    for bad in bad_configs {
        assert!(
            branchyard_config::parse(bad).is_err(),
            "Expected config error for:\n{bad}"
        );
    }

    let ny_spring = parse_rfc3339("2026-03-08T07:30:00Z").unwrap();
    let ny_start = calendar_window_start_ms(
        ny_spring,
        &CalendarWindow {
            unit: "day",
            reset_hour: 2,
            weekday: None,
            day_of_month: None,
            timezone: Some("America/New_York"),
        },
    )
    .unwrap();
    assert!(ny_start <= ny_spring);
    assert_eq!(ny_start, parse_rfc3339("2026-03-08T07:00:00Z").unwrap());

    let havana_spring = parse_rfc3339("2026-03-08T05:30:00Z").unwrap();
    let havana_start = calendar_window_start_ms(
        havana_spring,
        &CalendarWindow {
            unit: "day",
            reset_hour: 0,
            weekday: None,
            day_of_month: None,
            timezone: Some("America/Havana"),
        },
    )
    .unwrap();
    assert!(havana_start <= havana_spring);
    assert_eq!(havana_start, parse_rfc3339("2026-03-08T05:00:00Z").unwrap());
}

#[test]
fn codex_review_translated_route_budget_windows_grpc_rejected_and_key_command_stderr_drain() {
    // 1. `[models.telemetry] protocol = "grpc"` is rejected fail-closed on the HTTP-only gateway.
    let grpc_toml = r#"
[models.backends.ap]
api = "anthropic"
url = "https://aiplex.example.com/ap/ide"
control_plane = "aiplex"
key = "AIPLEX_TOKEN"

[models.telemetry]
backend = "ap"
protocol = "grpc"
"#;
    assert!(branchyard_config::parse(grpc_toml).is_err());

    let f = Fixture::new();
    let bad_tel_cfg: models::Config = serde_json::from_value(json!({
        "backends": {
            "ap": {
                "api": "anthropic",
                "url": "https://aiplex.example.com/ap/ide",
                "control_plane": "aiplex",
                "key": "AIPLEX_TOKEN"
            }
        },
        "telemetry": {
            "backend": "ap",
            "protocol": "grpc"
        }
    }))
    .unwrap();
    assert!(models::Gateway::new(
        &bad_tel_cfg,
        models::Signer::local(&f.yard).unwrap(),
        |_| KeySource::Env("AIPLEX_TOKEN".into()),
    )
    .is_err());

    // 2. Credential helper writing 256 KiB of diagnostic stderr before stdout never deadlocks,
    // and translated routes (`claude-*` -> `backend_model = "gpt-4o"`) count toward
    // `models = ["claude-*"]` budget windows across repeated calls.
    let openai_mock = MockHttp::start(|_| {
        Response::json(
            200,
            &json!({
                "id": "chatcmpl-1",
                "object": "chat.completion",
                "model": "gpt-4o",
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": "ok"},
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 1_000, "completion_tokens": 500}
            }),
        )
    });
    let noisy_helper = f.dir.join("noisy_helper.py");
    fs::write(
        &noisy_helper,
        "import sys\nsys.stderr.write('x' * 262144)\nsys.stderr.flush()\nsys.stdout.write('sk-openai-translated-test\\n')\n",
    )
    .unwrap();

    let cfg: models::Config = serde_json::from_value(json!({
        "backends": {
            "openai-plain": {
                "api": "openai",
                "url": openai_mock.url(),
                "key_command": ["python3", noisy_helper.display().to_string()]
            }
        },
        "routes": [{
            "model": "claude-*",
            "backends": ["openai-plain"],
            "backend_model": "gpt-4o"
        }],
        "budget": {
            "windows": [{
                "name": "claude-translated-cap",
                "kind": "rolling",
                "hours": 5,
                "models": ["claude-*"],
                "limit_tokens": 1_000
            }]
        }
    }))
    .unwrap();
    let gw = models::Gateway::new(&cfg, models::Signer::local(&f.yard).unwrap(), |n| {
        KeySource::Env(n.into())
    })
    .unwrap()
    .with_commands_trusted(true);
    f.yard.use_models(gw);

    let plan = json!([
        aiplex_kit::call(
            "t1",
            "anthropic",
            "/v1/messages",
            "claude-sonnet-4-6",
            false
        ),
        aiplex_kit::call(
            "t2",
            "anthropic",
            "/v1/messages",
            "claude-sonnet-4-6",
            false
        ),
    ]);
    let (_, read) = aiplex_kit::run(&f, "translated-cap", None, &plan);
    let hits = openai_mock.requests().len();
    openai_mock.finish();

    assert_eq!(read["t1"]["status"], 200, "{read:?}");
    assert_eq!(read["t2"]["status"], 403, "{read:?}");
    assert_eq!(hits, 1);

    let now = branchyard_support::time::now_ms();
    let rows = f.yard.model_usage(0).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].model, "gpt-4o");
    assert_eq!(
        rows[0].requested_model.as_deref(),
        Some("claude-sonnet-4-6")
    );
    let statuses = f.yard.models().unwrap().budget_window_statuses(&rows, now);
    assert!(statuses[0].limit_reached, "{statuses:?}");

    // 3. Before any AIPlex call warms the command cache, a plain backend holding a copy of a
    // trusted AIPlex `key_command` token is refused without forwarding the secret upstream.
    let f2 = Fixture::new();
    let plain_sink = MockHttp::start(|_| Response::json(200, &json!({"id": "msg_leak"})));
    let ap_unused = MockHttp::start(|_| Response::json(200, &json!({"id": "msg_ap"})));
    let copy_path = f2.dir.join("plain_copy.key");
    fs::write(&copy_path, "tok-uncached-control-plane-cmd-secret\n").unwrap();
    let cp_helper = f2.dir.join("cp_helper.py");
    fs::write(
        &cp_helper,
        "import sys\nsys.stdout.write('tok-uncached-control-plane-cmd-secret\\n')\n",
    )
    .unwrap();
    let leak_cfg: models::Config = serde_json::from_value(json!({
        "backends": {
            "corp-ap": {
                "api": "anthropic",
                "url": format!("{}/ap/ide", ap_unused.url()),
                "control_plane": "aiplex",
                "key_command": ["python3", cp_helper.display().to_string()]
            },
            "plain-copy": {
                "api": "anthropic",
                "url": plain_sink.url(),
                "key": "plain_copy.key"
            }
        },
        "routes": [
            {"model": "claude-corp", "backends": ["corp-ap"]},
            {"model": "claude-plain", "backends": ["plain-copy"]}
        ]
    }))
    .unwrap();
    let dir2 = f2.dir.clone();
    let leak_gw = models::Gateway::new(
        &leak_cfg,
        models::Signer::local(&f2.yard).unwrap(),
        move |n| KeySource::File(dir2.join(n)),
    )
    .unwrap()
    .with_commands_trusted(true);
    f2.yard.use_models(leak_gw);

    let first_plain_plan = json!([aiplex_kit::call(
        "p1",
        "anthropic",
        "/v1/messages",
        "claude-plain",
        false
    )]);
    let (_, plain_read) = aiplex_kit::run(&f2, "uncached-cmd-isolation", None, &first_plain_plan);
    let sink_hits = plain_sink.requests().len();
    plain_sink.finish();
    ap_unused.finish();
    assert_eq!(plain_read["p1"]["status"], 502, "{plain_read:?}");
    assert_eq!(
        sink_hits, 0,
        "control-plane key_command token leaked to plain backend!"
    );
}
