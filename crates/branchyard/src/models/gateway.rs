//! A turn's model gateway: an HTTP/1.1 reverse proxy on `std` threads,
//! one thread per connection, for as long as the turn runs.
//!
//! Paths:
//!
//! - `/anthropic/...` is Anthropic's API (`ANTHROPIC_BASE_URL`), such as
//!   `/anthropic/v1/messages`.
//! - `/openai/...` is OpenAI's (`OPENAI_BASE_URL` is `/openai/v1`), such
//!   as `/openai/v1/chat/completions` and `/openai/v1/responses`.
//! - `/backends/<name>/...` passes through to that backend as it is.
//!
//! The rest of the path and the query go to the backend after its base
//! URL's path. Every response is streamed to the harness as it arrives,
//! with `Transfer-Encoding: chunked` and `Connection: close`. A backend with
//! a compatibility layer ([`super::Compat`]) gets the request adapted, and
//! its answer read, by that layer (`gemini`).

use branchyard_support::best_effort;
use branchyard_support::{CondvarExt as _, LockExt as _};
use std::collections::HashMap;
use std::io::{self, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use branchyard_wire as wire;
use serde_json::{json, Value};

use super::translate;
use super::upstream::{self, Failure, Target};
use super::usage::{Asked, Collector, Meter, Observed};
use super::{
    audit, gemini, Api, Audit, Backend, Compat, ControlPlane, ControlPlaneCall, Gateway,
    Interception, ModelActivity, ModelCall, Tokens, UsageRecord, UsageState,
};
use crate::connectors::keys;
use crate::{Activity, RecordedEvent, Yard};
use branchyard_support::time::now_ms;

/// Largest request head and body the gateway takes.
const MAX_HEAD: usize = 64 * 1024;
const MAX_BODY: usize = 32 * 1024 * 1024;
/// Largest error body kept from a backend that is failed over.
const MAX_ERROR_BODY: usize = 1024 * 1024;
/// How long a turn's end waits for calls still in flight.
const DRAIN: Duration = Duration::from_secs(5);

/// What a turn's gateway knows.
pub(crate) struct TurnState {
    pub yard: Yard,
    pub gateway: Arc<Gateway>,
    /// The yard's public keys, which the token must verify against.
    pub jwks: Value,
    /// The turn's token: the only one this gateway takes.
    pub token: String,
    pub branch: String,
    /// The branch as tokens and usage name it (`<repo>/<branch>` on a
    /// server).
    pub by_branch: String,
    /// Root branch of this delegation DAG/swarm when the branch belongs to a
    /// delegation tree (`by_dag` correlation tag on AIPlex).
    pub by_dag: Option<String>,
    /// Short 12-hex digest of the turn's active skill set (`by_skill_set` tag).
    pub by_skill_set: Option<String>,
    /// Plus-delimited list of mounted `aiplex:<name>` skills (`by_skills` tag).
    pub by_skills: Option<String>,
    pub turn: u32,
    pub subject: String,
    /// The harness's catalog id, as the branch records it: the
    /// `by_harness` a control-plane backend is told.
    pub harness: String,
    /// The turn's W3C trace context, the one its harness is given: a
    /// control-plane backend is sent it as `traceparent`.
    pub trace_parent: Option<String>,
    /// The branch's cost limit, what it had spent before this turn, and
    /// what its children held of the limit when the turn started (the
    /// figure a call falls back on when the store cannot be read: each
    /// call reads what they hold then).
    pub max_usd: Option<f64>,
    pub cost_before: f64,
    pub held: f64,
    /// What this turn's calls cost so far.
    pub metered: Mutex<f64>,
    /// Number of usage rows in this turn that could not be written to the store.
    pub usage_gaps: AtomicU64,
    /// What signs the turn's tokens, and the token an AIPlex backend with
    /// a signed token is presented ([`super::BackendAuth::TurnToken`]).
    pub signer: Arc<dyn keys::TokenSigner>,
    /// The issuer of the turn's tokens.
    pub issuer: String,
    /// The tenant the branch acts in: `by_tenant`, and the subject
    /// `branchyard:<tenant>` of a signed token.
    pub tenant: String,
    /// The turn's deadline, which no token outlives.
    pub deadline_ms: Option<u64>,
    /// The signed tokens presented so far, by audience.
    pub signed: SignedTokens,
    /// Private per-branch telemetry file (`CTX_WINDOW_FILE`) updated
    /// atomically after each forwarded model call carrying token usage.
    pub window_file: Option<std::path::PathBuf>,
}

/// How long before it expires a signed token is replaced, so no call is
/// sent with one that expires on the way.
pub(crate) const RENEW_BEFORE_SECS: u64 = 120;

/// The longest a signed token lives: AIPlex refuses one whose `exp - iat`
/// is more than an hour.
pub(crate) const SIGNED_TOKEN_SECS: u64 = 3600;

/// The tokens a turn's gateway presents to AIPlex backends with a signed
/// token, by audience: signed once, and again only when close to expiry,
/// since signing may be a network call (Cloud KMS).
#[derive(Default)]
pub(crate) struct SignedTokens {
    held: Mutex<HashMap<String, Minted>>,
}

/// A signed token, its `exp`, and whether the turn's deadline set that
/// `exp` (then a new token would expire no later, so it is kept until it
/// expires).
pub(crate) type Minted = (String, u64, bool);

impl SignedTokens {
    /// The token for `audience` at `now` (seconds), made by `mint` when
    /// there is none, it has expired, or it expires within
    /// [`RENEW_BEFORE_SECS`] and a new one would live longer.
    pub(crate) fn get(
        &self,
        audience: &str,
        now: u64,
        mint: impl FnOnce() -> Result<Minted, String>,
    ) -> Result<String, String> {
        let mut held = self.held.lock_recovering("signed tokens");
        if let Some((token, exp, capped)) = held.get(audience) {
            let fresh = now.saturating_add(RENEW_BEFORE_SECS) < *exp;
            if fresh || (*capped && now < *exp) {
                return Ok(token.clone());
            }
        }
        let minted = mint()?;
        let token = minted.0.clone();
        held.insert(audience.to_owned(), minted);
        Ok(token)
    }
}

/// Who a signed token speaks for: the turn's issuer, tenant, branch (as
/// usage names it), optional delegation DAG root, acting subject, turn and
/// deadline.
pub(crate) struct Signing<'a> {
    pub issuer: &'a str,
    pub tenant: &'a str,
    pub by_branch: &'a str,
    pub by_dag: Option<&'a str>,
    pub subject: &'a str,
    pub turn: u32,
    pub deadline_ms: Option<u64>,
}

/// What a turn's signed token for `audience` says, minted at `now`
/// (seconds): contract section 7. It carries none of the turn's scopes
/// (`by_grants` is empty: the claims type has no way to leave it out), and
/// expires an hour after `now` at most, and not after the deadline.
pub(crate) fn signed_claims(
    turn: &Signing<'_>,
    audience: &str,
    now: u64,
) -> Result<keys::Claims, String> {
    if !super::federable_tenant(turn.tenant) {
        return Err(format!(
            "the tenant {:?} cannot be named in the token's subject (branchyard:<tenant>, 1 to \
             128 of A-Z a-z 0-9 . _ @ + -)",
            turn.tenant
        ));
    }
    let mut exp = now + SIGNED_TOKEN_SECS;
    if let Some(deadline) = turn.deadline_ms {
        // A token never outlives the turn: past its deadline there is none.
        let deadline = deadline / 1000;
        if deadline <= now {
            return Err("the turn's deadline has passed, so no token is signed".to_owned());
        }
        exp = exp.min(deadline);
    }
    let actor_sub = {
        let trimmed = turn.subject.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    };
    let act = actor_sub
        .as_ref()
        .map(|sub| keys::ActorClaim { sub: sub.clone() });
    let by_dag = turn
        .by_dag
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(fit_tag_name)
        .filter(|s| tag_value_ok(s));
    Ok(keys::Claims {
        iss: turn.issuer.to_owned(),
        aud: audience.to_owned(),
        sub: format!("branchyard:{}", turn.tenant),
        iat: now,
        exp,
        jti: keys::random_id().map_err(|e| e.to_string())?,
        by_tenant: turn.tenant.to_owned(),
        by_branch: turn.by_branch.to_owned(),
        by_dag,
        by_actor: actor_sub,
        act,
        by_turn: turn.turn.to_string(),
        by_grants: Vec::new(),
        by_purpose: Some(super::AIPLEX_PURPOSE.to_owned()),
        by_models: None,
        by_network: None,
        by_delegation: None,
        by_manifest: None,
    })
}

impl TurnState {
    /// The signed token for an AIPlex backend whose audience is
    /// `audience`, made or reused ([`SignedTokens`]).
    pub(crate) fn signed_token(&self, audience: &str) -> Result<String, String> {
        let now = now_ms() / 1000;
        self.signed.get(audience, now, || {
            let signing = Signing {
                issuer: &self.issuer,
                tenant: &self.tenant,
                by_branch: &self.by_branch,
                by_dag: self.by_dag.as_deref(),
                subject: &self.subject,
                turn: self.turn,
                deadline_ms: self.deadline_ms,
            };
            let claims = signed_claims(&signing, audience, now)?;
            let token = self
                .signer
                .sign(&claims)
                .map_err(|e| format!("the signer refused: {e}"))?;
            let capped = claims.exp < now + SIGNED_TOKEN_SECS;
            Ok((token, claims.exp, capped))
        })
    }
}

/// A running turn gateway; stopped when dropped.
pub struct TurnGateway {
    state: Arc<TurnState>,
    stop: Arc<AtomicBool>,
    address: SocketAddr,
    in_flight: Arc<(Mutex<usize>, Condvar)>,
    thread: Option<JoinHandle<()>>,
    /// Its entry in the registry, removed when the gateway stops.
    service: Option<crate::services::Registration>,
}

impl TurnGateway {
    pub(crate) fn start(listener: TcpListener, state: Arc<TurnState>) -> io::Result<TurnGateway> {
        let address = listener.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let in_flight = Arc::new((Mutex::new(0usize), Condvar::new()));
        let thread = {
            let (state, stop, in_flight) = (state.clone(), stop.clone(), in_flight.clone());
            std::thread::Builder::new()
                .name("by-models".into())
                .spawn(move || accept(listener, state, stop, in_flight))?
        };
        Ok(TurnGateway {
            state,
            stop,
            address,
            in_flight,
            thread: Some(thread),
            service: None,
        })
    }

    /// Keep `service`, the gateway's registry entry, for as long as it runs.
    pub(crate) fn registered(mut self, service: Option<crate::services::Registration>) -> Self {
        self.service = service;
        self
    }

    /// What this turn's calls have cost so far.
    pub fn metered(&self) -> f64 {
        *self.state.metered.lock_recovering("metered")
    }

    /// Number of usage rows in this turn that failed to write to the store.
    pub fn usage_gaps(&self) -> u64 {
        self.state.usage_gaps.load(Ordering::SeqCst)
    }

    /// Stop taking calls, wait a little for those in flight, and return
    /// what the turn's calls cost.
    pub fn finish(mut self) -> f64 {
        self.shut();
        self.metered()
    }

    /// Stop taking calls, wait a little for those in flight, and return
    /// `(metered_cost_usd, usage_gaps)`.
    pub fn finish_with_gaps(mut self) -> (f64, u64) {
        self.shut();
        (self.metered(), self.usage_gaps())
    }

    fn shut(&mut self) {
        if self.stop.swap(true, Ordering::SeqCst) {
            return;
        }
        // Gone from the registry before it stops answering.
        self.service.take();
        // Wake the accept loop.
        let mut wake = self.address;
        if wake.ip().is_unspecified() {
            wake.set_ip(match wake {
                SocketAddr::V4(_) => std::net::Ipv4Addr::LOCALHOST.into(),
                SocketAddr::V6(_) => std::net::Ipv6Addr::LOCALHOST.into(),
            });
        }
        best_effort(
            "connect to wake the accept loop",
            TcpStream::connect_timeout(&wake, Duration::from_secs(1)),
        );
        if let Some(thread) = self.thread.take() {
            branchyard_support::join_reporting("model gateway accept", thread);
        }
        let (count, idle) = &*self.in_flight;
        let deadline = Instant::now() + DRAIN;
        let mut active = count.lock_recovering("count");
        while *active > 0 {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            active = idle.wait_timeout_recovering(active, left, "idle").0;
        }
    }
}

impl Drop for TurnGateway {
    fn drop(&mut self) {
        self.shut();
    }
}

fn accept(
    listener: TcpListener,
    state: Arc<TurnState>,
    stop: Arc<AtomicBool>,
    in_flight: Arc<(Mutex<usize>, Condvar)>,
) {
    static THREADS: AtomicUsize = AtomicUsize::new(0);
    for stream in listener.incoming() {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        let Ok(stream) = stream else { continue };
        let (state, in_flight) = (state.clone(), in_flight.clone());
        *in_flight.0.lock_recovering("in-flight count") += 1;
        let n = THREADS.fetch_add(1, Ordering::Relaxed);
        let spawned = std::thread::Builder::new()
            .name(format!("by-models-{n}"))
            .spawn(move || {
                handle(stream, &state);
                let (count, idle) = &*in_flight;
                *count.lock_recovering("count") -= 1;
                idle.notify_all();
            });
        if spawned.is_err() {
            return;
        }
    }
}

/// A request from the harness.
pub(crate) struct Request {
    pub method: String,
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Read one request from the harness, through the wire codec: a head it
/// cannot frame (both `Content-Length` and `Transfer-Encoding`, a bad chunk
/// size, a body cut short) is an `Err`, which the caller answers with 400.
pub(crate) fn read_request(
    reader: &mut BufReader<TcpStream>,
    out: &mut TcpStream,
) -> Result<Option<Request>, String> {
    let bad = |e: wire::WireError| format!("the request is malformed: {e}");
    let Some(head) = wire::read_request_head(reader, MAX_HEAD).map_err(bad)? else {
        return Ok(None);
    };
    let framing = wire::request_framing(&head.headers).map_err(bad)?;
    let expects = wire::header(&head.headers, "expect")
        .is_some_and(|v| v.eq_ignore_ascii_case("100-continue"));
    if expects && framing != wire::Framing::None {
        best_effort(
            "send 100 Continue",
            out.write_all(b"HTTP/1.1 100 Continue\r\n\r\n"),
        );
    }
    let body = wire::read_body(&mut *reader, framing, MAX_BODY).map_err(bad)?;
    Ok(Some(Request {
        method: head.method,
        target: head.target,
        headers: head.headers,
        body,
    }))
}

/// Which API a path is, and the path to send on; a `/backends/<name>`
/// path names its backend.
fn route(target: &str) -> Option<(Api, String, Option<String>)> {
    let rest_of = |rest: &str| -> Option<String> {
        match rest.is_empty() || rest.starts_with('/') || rest.starts_with('?') {
            true => Some(rest.to_owned()),
            false => None,
        }
    };
    if let Some(rest) = target.strip_prefix("/anthropic") {
        return Some((Api::Anthropic, rest_of(rest)?, None));
    }
    if let Some(rest) = target.strip_prefix("/openai") {
        return Some((Api::Openai, rest_of(rest)?, None));
    }
    if let Some(rest) = target.strip_prefix("/genai") {
        return Some((Api::Genai, rest_of(rest)?, None));
    }
    if let Some(rest) = target
        .strip_prefix("/google-businessaicode")
        .or_else(|| target.strip_prefix("/businessaicode"))
    {
        return Some((Api::BusinessAiCode, rest_of(rest)?, None));
    }
    let rest = target.strip_prefix("/backends/")?;
    let (name, path) = match rest.find(['/', '?']) {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    (!name.is_empty()).then(|| (Api::Generic, path.to_owned(), Some(name.to_owned())))
}

/// Extract OTLP signal name (`"traces"`, `"metrics"`, or `"logs"`) when
/// `target` addresses the loopback `/otlp/v1/*` receiver.
fn otlp_signal(target: &str) -> Option<&'static str> {
    let path = target.split_once('?').map_or(target, |(p, _)| p);
    match path {
        "/otlp/v1/traces" => Some("traces"),
        "/otlp/v1/metrics" => Some("metrics"),
        "/otlp/v1/logs" => Some("logs"),
        _ => None,
    }
}

fn percent_decode_query(raw: &str, decode_plus: bool) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            ) {
                out.push(((hi << 4) | lo) as u8);
                i += 3;
                continue;
            }
        } else if decode_plus && bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Extract an optional `?key=<token>` query parameter (matching parameter name
/// `"key"` ASCII case-insensitively after percent-decoding) and return the
/// path with all `"key"` segments stripped while preserving remaining raw
/// query segments byte-for-byte.
fn strip_and_extract_query_key(raw: &str) -> Result<(String, Option<String>), String> {
    let Some((base, query)) = raw.split_once('?') else {
        return Ok((raw.to_owned(), None));
    };
    if query.is_empty() {
        return Ok((raw.to_owned(), None));
    }
    let mut found: Option<String> = None;
    let mut kept: Vec<&str> = Vec::new();
    for seg in query.split('&') {
        let (raw_name, raw_val) = match seg.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (seg, None),
        };
        let decoded_name = percent_decode_query(raw_name, true);
        if decoded_name.trim().eq_ignore_ascii_case("key") {
            let val = percent_decode_query(raw_val.unwrap_or(""), false);
            let trimmed = val.trim();
            if trimmed.is_empty() {
                return Err("the key query parameter is empty".into());
            }
            if let Some(prev) = &found {
                if !same(prev, trimmed) {
                    return Err("conflicting key query parameters were sent".into());
                }
            } else {
                found = Some(trimmed.to_owned());
            }
        } else {
            kept.push(seg);
        }
    }
    let stripped = if kept.is_empty() {
        base.to_owned()
    } else {
        format!("{base}?{}", kept.join("&"))
    };
    Ok((stripped, found))
}

/// The token the harness presented: `x-api-key`, a bearer token, or
/// `x-goog-api-key`.
pub(crate) fn presented(request: &Request) -> Option<&str> {
    request
        .header("x-api-key")
        .or_else(|| {
            request
                .header("authorization")
                .and_then(|v| {
                    v.strip_prefix("Bearer ")
                        .or_else(|| v.strip_prefix("bearer "))
                })
                .map(str::trim)
        })
        .or_else(|| request.header("x-goog-api-key"))
}

pub(crate) fn same(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

/// The models the presented token allows, or why it is refused: it must
/// be this turn's token, verify against the yard's keys, be unexpired, and
/// carry a model scope.
fn authorize(state: &TurnState, token: Option<&str>) -> Result<Vec<String>, String> {
    let token = token.ok_or("no token was presented")?;
    if !same(token, &state.token) {
        return Err("the token is not this turn's".into());
    }
    let claims = keys::verify(&state.jwks, token)?;
    let claims: keys::Claims =
        serde_json::from_value(claims).map_err(|e| format!("the token's claims: {e}"))?;
    if claims.exp <= now_ms() / 1000 {
        return Err("the token has expired".into());
    }
    if claims.by_purpose.is_some()
        || claims.by_branch != state.by_branch
        || claims.by_turn != state.turn.to_string()
    {
        return Err("the token is not this turn's".into());
    }
    claims
        .by_models
        .ok_or_else(|| "the token carries no model scope".to_owned())
}

/// An error in `api`'s own shape.
fn error_body(api: Api, status: u16, message: &str) -> String {
    let kind = match status {
        401 => "authentication_error",
        403 => "permission_error",
        404 => "not_found_error",
        429 => "rate_limit_error",
        _ => "api_error",
    };
    match api {
        Api::Anthropic => json!({"type": "error", "error": {"type": kind, "message": message}}),
        Api::Genai | Api::BusinessAiCode => {
            let g_status = match status {
                400 => "INVALID_ARGUMENT",
                401 => "UNAUTHENTICATED",
                403 => "PERMISSION_DENIED",
                404 => "NOT_FOUND",
                429 => "RESOURCE_EXHAUSTED",
                _ => "INTERNAL",
            };
            json!({"error": {"code": status, "message": message, "status": g_status}})
        }
        Api::Openai | Api::Generic => {
            json!({"error": {"message": message, "type": kind, "code": kind}})
        }
    }
    .to_string()
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        _ => "Error",
    }
}

/// Answer the harness without forwarding.
fn refuse(
    out: &mut TcpStream,
    api: Api,
    status: u16,
    decision: &str,
    message: &str,
    extra: &[(&str, String)],
) {
    let body = error_body(api, status, message);
    let mut head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         Connection: close\r\nX-Branchyard-Gateway: {decision}\r\n",
        reason_phrase(status),
        body.len()
    );
    for (name, value) in extra {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    best_effort("send the refusal head", out.write_all(head.as_bytes()));
    best_effort("send the refusal body", out.write_all(body.as_bytes()));
    best_effort("flush the refusal", out.flush());
}

/// Hop-by-hop headers, and those the gateway sets itself.
fn dropped(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    matches!(
        name.as_str(),
        "host"
            | "connection"
            | "keep-alive"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "content-length"
            | "expect"
            | "authorization"
            | "x-api-key"
            | "x-goog-api-key"
            | "api-key"
            | "accept-encoding"
    ) || name.starts_with("proxy-")
        || name.starts_with("x-branchyard-")
}

const FALLBACK_ANTHROPIC_ROUTES: &[&str] = &[
    "POST /v1/messages",
    "POST /v1/messages/count_tokens",
    "GET /v1/models",
];
const FALLBACK_OPENAI_ROUTES: &[&str] = &[
    "POST /v1/chat/completions",
    "POST /v1/responses",
    "GET /v1/models",
];
const FALLBACK_GENAI_ROUTES: &[&str] = &[
    "GET /v1beta/models",
    "POST /v1beta/models/*:*",
    "POST /v1beta1/projects/*/locations/*/publishers/*/models/*:*",
    "POST /v1/projects/*/locations/*/publishers/*/models/*:*",
    "POST /v*/projects/*/locations/*:*",
    "GET /v*/projects/*/locations/*:*",
    "GET /v*:fetchLicenses",
    "POST /v*:*",
];

/// Declarative control-plane routes for `api`, sourced from
/// `catalog/harnesses.toml` (`provider.control_plane_routes`).
fn catalog_routes(api: Api) -> Vec<&'static str> {
    if let Some(provider) = branchyard_harness::catalog::provider(api.as_str()) {
        if !provider.control_plane_routes.is_empty() {
            return provider
                .control_plane_routes
                .iter()
                .map(String::as_str)
                .collect();
        }
    }
    match api {
        Api::Anthropic => FALLBACK_ANTHROPIC_ROUTES.to_vec(),
        Api::Openai => FALLBACK_OPENAI_ROUTES.to_vec(),
        Api::Genai | Api::BusinessAiCode => FALLBACK_GENAI_ROUTES.to_vec(),
        Api::Generic => Vec::new(),
    }
}

/// Match one segment pattern (such as `"*"` or `"v*"`) against a non-empty,
/// unnormalized URL path segment.
fn segment_glob_matches(pat: &str, seg: &str) -> bool {
    if seg.is_empty() {
        return false;
    }
    if pat == "*" {
        return true;
    }
    if pat == "v*" {
        let mut bytes = seg.bytes();
        return bytes.next() == Some(b'v')
            && bytes.next().is_some_and(|b| (b'1'..=b'9').contains(&b))
            && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    }
    if !pat.contains('*') {
        return pat == seg;
    }
    branchyard_provision::connectors::glob_match(pat, seg)
}

/// Match `"METHOD /path/pattern"` strictly against `(method, raw_path)`
/// without path normalization (trailing slashes, empty segments, `.`/`..`,
/// percent-escapes, `#`, `;`, and backslashes are rejected).
pub(crate) fn route_pattern_matches(pattern: &str, method: &str, raw_path: &str) -> bool {
    let Some((pat_method, pat_path)) = pattern.split_once(' ') else {
        return false;
    };
    if pat_method != "*" && pat_method != method {
        return false;
    }
    let path = raw_path.split_once('?').map_or(raw_path, |(p, _)| p);
    if !path.starts_with('/')
        || path.len() < 2
        || path.ends_with('/')
        || !path
            .bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b'%' | b'#' | b';' | b'\\'))
    {
        return false;
    }
    let segs: Vec<&str> = path[1..].split('/').collect();
    if segs.iter().any(|s| s.is_empty() || *s == "." || *s == "..") {
        return false;
    }
    if !pat_path.starts_with('/') || pat_path.len() < 2 {
        return false;
    }
    let pat_segs: Vec<&str> = pat_path[1..].split('/').collect();
    if pat_segs.len() != segs.len() {
        return false;
    }
    for (pat_seg, seg) in pat_segs.into_iter().zip(segs) {
        if let Some((left_pat, right_pat)) = pat_seg.split_once(':') {
            let Some((left, right)) = seg.split_once(':') else {
                return false;
            };
            if !segment_glob_matches(left_pat, left) || !segment_glob_matches(right_pat, right) {
                return false;
            }
        } else if !segment_glob_matches(pat_seg, seg) {
            return false;
        }
    }
    true
}

/// Whether `method path` is one of the catalog's default control-plane routes
/// for `api`.
fn listed_route(api: Api, method: &str, path: &str) -> bool {
    catalog_routes(api)
        .into_iter()
        .any(|pat| route_pattern_matches(pat, method, path))
}

/// Whether `gateway` serves `(api, method, path)` when a control plane is
/// configured: either a catalog route for `api`, or an explicit
/// `allowed_routes` pattern on a backend compatible with `api`.
fn gateway_allows_route(gateway: &Gateway, api: Api, method: &str, path: &str) -> bool {
    listed_route(api, method, path)
        || gateway.backends.iter().any(|b| {
            !b.allowed_routes.is_empty()
                && (api.accepts_from(b.api, b.control_plane.is_some()) || api.translates_to(b.api))
                && b.allowed_routes
                    .iter()
                    .any(|pat| route_pattern_matches(pat, method, path))
        })
}

/// Whether `backend` accepts `(api, method, path)` under its per-backend
/// `allowed_routes` (or the catalog's default routes when `allowed_routes`
/// is empty beside a control plane).
fn backend_allows_route(
    gateway: &Gateway,
    backend: &Backend,
    api: Api,
    method: &str,
    path: &str,
) -> bool {
    if !backend.allowed_routes.is_empty() {
        return backend
            .allowed_routes
            .iter()
            .any(|pat| route_pattern_matches(pat, method, path));
    }
    if gateway.has_control_plane() {
        return listed_route(api, method, path);
    }
    true
}

/// Why `method path` is not served for `api` while a control plane is
/// configured: what was asked, and the routes that are. The harness chose
/// the method and the path, so they are shown only when short and
/// printable.
fn not_a_listed_route(api: Api, method: &str, path: &str) -> String {
    let asked = shown_request(method, path);
    let routes = catalog_routes(api);
    format!(
        "{asked} is not a route the gateway serves while a control plane is configured ({})",
        routes.join(", ")
    )
}

/// Extract `(optional_model, verb)` from a GenAI / Business AI Code `:verb`
/// path (`.../models/<model>:<verb>` or `...:<verb>`).
fn genai_path_model_and_verb(raw_path: &str) -> Option<(Option<&str>, &str)> {
    let path = raw_path.split_once('?').map_or(raw_path, |(p, _)| p);
    let segs: Vec<&str> = path.strip_prefix('/')?.split('/').collect();
    let last = *segs.last()?;
    let (left, verb) = last.split_once(':')?;
    if left.is_empty() || verb.is_empty() {
        return None;
    }
    if segs.len() >= 2 && segs[segs.len() - 2] == "models" {
        Some((Some(left), verb))
    } else {
        Some((None, verb))
    }
}

fn strip_models_prefix(model: &str) -> &str {
    model.strip_prefix("models/").unwrap_or(model)
}

fn clean_genai_model(raw: &str) -> &str {
    strip_models_prefix(raw.trim()).trim()
}

/// Extract the requested model from `json` or `path` for `api`.
fn extract_request_model(api: Api, path: &str, json: Option<&Value>) -> String {
    if !matches!(api, Api::Genai | Api::BusinessAiCode) {
        return json
            .and_then(|j| j.get("model"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_default();
    }
    if let Some((Some(path_model), _)) = genai_path_model_and_verb(path) {
        let cleaned = clean_genai_model(path_model);
        if !cleaned.is_empty() {
            return cleaned.to_owned();
        }
    }
    if let Some(j) = json {
        let candidates = [
            j.get("model").and_then(Value::as_str),
            j.get("request")
                .and_then(|r| r.get("model"))
                .and_then(Value::as_str),
            j.get("aicode")
                .and_then(|a| a.get("experience"))
                .and_then(Value::as_str),
            j.get("metadata")
                .and_then(|m| m.get("aicode"))
                .and_then(|a| a.get("experience"))
                .and_then(Value::as_str),
            j.get("experience").and_then(Value::as_str),
            j.get("requests")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(|item| item.get("model"))
                .and_then(Value::as_str),
        ];
        for cand in candidates.into_iter().flatten() {
            let cleaned = clean_genai_model(cand);
            if !cleaned.is_empty() {
                return cleaned.to_owned();
            }
        }
    }
    String::new()
}

fn is_genai_generation_verb(verb: &str) -> bool {
    matches!(
        verb,
        "generateContent"
            | "streamGenerateContent"
            | "batchGenerateContent"
            | "countTokens"
            | "embedContent"
            | "batchEmbedContents"
            | "predict"
            | "streamRawPredict"
            | "completeCode"
            | "generateCode"
            | "generateChat"
    )
}

/// Whether `(api, method, path)` is a model-list discovery route (`GET /v1/models`
/// or `GET /v1beta/models`).
fn is_model_listing(api: Api, method: &str, path: &str) -> bool {
    if method != "GET" {
        return false;
    }
    let clean = path.split_once('?').map_or(path, |(p, _)| p);
    match api {
        Api::Anthropic | Api::Openai | Api::Generic => clean == "/v1/models",
        Api::Genai | Api::BusinessAiCode => clean == "/v1beta/models",
    }
}

/// Whether `(api, method, path)` is an explicitly allowlisted model-less
/// control-plane or telemetry RPC on `Genai` / `BusinessAiCode`
/// (`:fetchLicenses`, `:recordTelemetry`, `:loadCodeAssist`, `:onboardUser`, or
/// listed `GET` routes).
fn is_model_less_control_rpc(api: Api, method: &str, path: &str) -> bool {
    if !matches!(api, Api::Genai | Api::BusinessAiCode) {
        return false;
    }
    if method == "GET" {
        return listed_route(api, method, path);
    }
    if method == "POST" {
        if let Some((None, verb)) = genai_path_model_and_verb(path) {
            return matches!(
                verb,
                "fetchLicenses" | "recordTelemetry" | "loadCodeAssist" | "onboardUser"
            );
        }
    }
    false
}

/// What follows a plain backend's name in the reason it was not sent a
/// call, before the name of the control-plane backend whose token its key
/// holds: the event's reason has both names, the harness's answer the
/// plain backend's only.
const HOLDS_A_TOKEN: &str = ": its key holds the token of the control-plane backend ";

/// The routes whose body is JSON by their API's definition, with the model
/// in it: what the gateway reads before it routes.
#[cfg_attr(not(test), allow(dead_code))]
const JSON_ROUTES: [&str; 4] = [
    "/v1/messages",
    "/v1/messages/count_tokens",
    "/v1/chat/completions",
    "/v1/responses",
];

fn is_json_route(method: &str, route: &str) -> bool {
    if method != "POST" {
        return false;
    }
    if JSON_ROUTES.contains(&route) {
        return true;
    }
    genai_path_model_and_verb(route).is_some_and(|(_, verb)| is_genai_generation_verb(verb))
}

/// How many top-level members of the JSON object `body` are named `model`:
/// spelled exactly so, and in another letter case (`Model`, `MODEL`). A
/// parser may keep the first of two members, or the last, or match the
/// name without regard to case (Go's does, and AIPlex is written in Go), so
/// only one member, spelled `model`, names the same model to everyone.
fn model_members(body: &[u8]) -> (usize, usize) {
    struct Count;
    impl<'de> serde::de::Visitor<'de> for Count {
        type Value = (usize, usize);

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a JSON object")
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> Result<Self::Value, A::Error> {
            let (mut exact, mut other) = (0, 0);
            while let Some(name) = map.next_key::<String>()? {
                map.next_value::<serde::de::IgnoredAny>()?;
                match (name == "model", name.eq_ignore_ascii_case("model")) {
                    (true, _) => exact += 1,
                    (false, true) => other += 1,
                    (false, false) => {}
                }
            }
            Ok((exact, other))
        }
    }
    let mut body = serde_json::Deserializer::from_slice(body);
    serde::Deserializer::deserialize_map(&mut body, Count).unwrap_or((0, 0))
}

/// Inspect raw JSON bytes on `Genai` / `BusinessAiCode` requests for duplicate
/// or non-lowercase envelope keys (`model`, `experience`, `request`, `requests`,
/// `aicode`, `metadata`, and their nested `model` / `experience` / `aicode`
/// children) before `serde_json::Value` collapses duplicate map keys.
fn genai_envelope_hazard(body: &[u8]) -> Option<&'static str> {
    use serde::de::{DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};

    #[derive(Clone, Copy)]
    enum Scope {
        Root,
        ModelOnly,
        ExperienceOnly,
        Metadata,
        RequestsSeq,
    }

    impl Scope {
        fn watched(self) -> &'static [&'static str] {
            match self {
                Scope::Root => &[
                    "model",
                    "experience",
                    "request",
                    "requests",
                    "aicode",
                    "metadata",
                ],
                Scope::ModelOnly => &["model"],
                Scope::ExperienceOnly => &["experience"],
                Scope::Metadata => &["aicode"],
                Scope::RequestsSeq => &[],
            }
        }
    }

    struct Check(Scope);

    impl<'de> DeserializeSeed<'de> for Check {
        type Value = Option<&'static str>;

        fn deserialize<D: serde::Deserializer<'de>>(
            self,
            deserializer: D,
        ) -> Result<Self::Value, D::Error> {
            deserializer.deserialize_any(self)
        }
    }

    impl<'de> Visitor<'de> for Check {
        type Value = Option<&'static str>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("any JSON value")
        }

        fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut found = None;
            while let Some(res) = match self.0 {
                Scope::RequestsSeq => seq.next_element_seed(Check(Scope::ModelOnly))?,
                _ => seq.next_element::<IgnoredAny>()?.map(|_| None),
            } {
                if found.is_none() {
                    found = res;
                }
            }
            Ok(found)
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut seen: Vec<&'static str> = Vec::new();
            let mut found: Option<&'static str> = None;
            while let Some(key) = map.next_key::<String>()? {
                let mut matched_target: Option<&'static str> = None;
                for &target in self.0.watched() {
                    if key.eq_ignore_ascii_case(target) {
                        if key != target && found.is_none() {
                            found = Some(
                                "has a model or experience envelope field in another letter case",
                            );
                        }
                        if seen.contains(&target) && found.is_none() {
                            found =
                                Some("names a model or experience envelope field more than once");
                        }
                        seen.push(target);
                        matched_target = Some(target);
                        break;
                    }
                }
                let child_scope = match (self.0, matched_target) {
                    (Scope::Root, Some("request")) => Some(Scope::ModelOnly),
                    (Scope::Root, Some("aicode")) => Some(Scope::ExperienceOnly),
                    (Scope::Root, Some("metadata")) => Some(Scope::Metadata),
                    (Scope::Root, Some("requests")) => Some(Scope::RequestsSeq),
                    (Scope::Metadata, Some("aicode")) => Some(Scope::ExperienceOnly),
                    _ => None,
                };
                if let Some(sub) = child_scope {
                    let sub_res = map.next_value_seed(Check(sub))?;
                    if found.is_none() {
                        found = sub_res;
                    }
                } else {
                    map.next_value::<IgnoredAny>()?;
                }
            }
            Ok(found)
        }
    }

    let mut de = serde_json::Deserializer::from_slice(body);
    Check(Scope::Root).deserialize(&mut de).ok().flatten()
}

/// Validate `Genai` and `BusinessAiCode` request bodies and path models on both
/// control-plane and plain backends so empty, bare `"models/"`, non-string,
/// duplicate, wrong-cased, or conflicting model/experience fields never bypass
/// `ModelAccess` or route confinement.
fn unread_genai_body(
    api: Api,
    request: &Request,
    path: &str,
    json: Option<&Value>,
) -> Option<String> {
    if !matches!(api, Api::Genai | Api::BusinessAiCode) {
        return None;
    }
    let route = path.split_once('?').map_or(path, |(route, _)| route);
    let what = shown_request(&request.method, route);
    let refused = |why: &str| Some(format!("the body of {what} {why}"));
    let model_less = is_model_less_control_rpc(api, &request.method, route);

    if request.method == "POST" && !model_less {
        if let Some(coding) = encoded(&request.headers) {
            return refused(&format!("is encoded ({coding})"));
        }
        if json.is_none() {
            return refused("is not valid JSON");
        }
        if json.is_some_and(|j| !j.is_object()) {
            return refused("is not a JSON object");
        }
    }

    let mut candidates: Vec<String> = Vec::new();
    if let Some((Some(pm), _)) = genai_path_model_and_verb(route) {
        let cleaned = clean_genai_model(pm);
        if cleaned.is_empty() {
            return refused("names an empty model in its path");
        }
        candidates.push(cleaned.to_owned());
    }

    if let Some(object) = json.and_then(Value::as_object) {
        if let Some(hazard) = genai_envelope_hazard(&request.body) {
            return refused(hazard);
        }
        let check_model_val = |val: &Value, label: &str| -> Result<String, String> {
            let Some(s) = val.as_str() else {
                return Err(format!("names a {label} that is not a string"));
            };
            let cleaned = clean_genai_model(s);
            if cleaned.is_empty() {
                return Err(format!("names an empty {label}"));
            }
            Ok(cleaned.to_owned())
        };
        if let Some(v) = object.get("model") {
            match check_model_val(v, "model") {
                Ok(c) => candidates.push(c),
                Err(why) => return refused(&why),
            }
        }
        if let Some(v) = object.get("experience") {
            match check_model_val(v, "experience") {
                Ok(c) => candidates.push(c),
                Err(why) => return refused(&why),
            }
        }
        if let Some(req_val) = object.get("request") {
            if !req_val.is_null() {
                let Some(req_obj) = req_val.as_object() else {
                    return refused("has a non-object request field");
                };
                if let Some(v) = req_obj.get("model") {
                    match check_model_val(v, "request.model") {
                        Ok(c) => candidates.push(c),
                        Err(why) => return refused(&why),
                    }
                }
            }
        }
        if let Some(ac_val) = object.get("aicode") {
            if !ac_val.is_null() {
                let Some(ac_obj) = ac_val.as_object() else {
                    return refused("has a non-object aicode field");
                };
                if let Some(v) = ac_obj.get("experience") {
                    match check_model_val(v, "aicode.experience") {
                        Ok(c) => candidates.push(c),
                        Err(why) => return refused(&why),
                    }
                }
            }
        }
        if let Some(meta_val) = object.get("metadata") {
            if let Some(meta_obj) = meta_val.as_object() {
                if let Some(ac_val) = meta_obj.get("aicode") {
                    if !ac_val.is_null() {
                        let Some(ac_obj) = ac_val.as_object() else {
                            return refused("has a non-object metadata.aicode field");
                        };
                        if let Some(v) = ac_obj.get("experience") {
                            match check_model_val(v, "metadata.aicode.experience") {
                                Ok(c) => candidates.push(c),
                                Err(why) => return refused(&why),
                            }
                        }
                    }
                }
            }
        }
        if let Some(reqs_val) = object.get("requests") {
            if !reqs_val.is_null() {
                let Some(arr) = reqs_val.as_array() else {
                    return refused("has a non-array requests field");
                };
                let is_batch = genai_path_model_and_verb(route).is_some_and(|(_, verb)| {
                    matches!(verb, "batchGenerateContent" | "batchEmbedContents")
                });
                if is_batch && arr.is_empty() {
                    return refused("has an empty requests array");
                }
                for item in arr {
                    let Some(item_obj) = item.as_object() else {
                        return refused("has a non-object item in requests");
                    };
                    if let Some(v) = item_obj.get("model") {
                        match check_model_val(v, "requests[].model") {
                            Ok(c) => candidates.push(c),
                            Err(why) => return refused(&why),
                        }
                    }
                }
            }
        }
    }

    if let Some(first) = candidates.first() {
        if candidates.iter().any(|c| c != first) {
            return refused("names conflicting models or experiences across its path and body");
        }
    } else if request.method == "POST" && !model_less {
        return refused("names no model or experience");
    }

    None
}

/// `method path` as a message may show them, the path before any query: the
/// harness chose both, so only when short and printable.
fn shown_request(method: &str, path: &str) -> String {
    let path = path.split_once('?').map_or(path, |(path, _)| path);
    let printable = |text: &str, most: usize| {
        !text.is_empty() && text.len() <= most && text.bytes().all(|b| b.is_ascii_graphic())
    };
    match printable(method, 16) && printable(path, 96) {
        true => format!("{method} {path}"),
        false => "this request".to_owned(),
    }
}

/// Why `request` is not routed by a gateway that has a control plane: the
/// gateway did not read its model as a backend will.
fn unread_body(request: &Request, path: &str, json: Option<&Value>) -> Option<String> {
    let route = path.split_once('?').map_or(path, |(route, _)| route);
    let json_route = is_json_route(&request.method, route);
    let what = shown_request(&request.method, route);
    let refused = |why: &str| {
        Some(format!(
            "the body of {what} {why}; with a control plane configured the gateway routes \
             such a request only when it read the model as the backend will"
        ))
    };
    if json_route {
        if let Some(coding) = encoded(&request.headers) {
            return refused(&format!("is encoded ({coding})"));
        }
        if json.is_none() {
            return refused(
                "is not JSON the gateway can read (valid UTF-8, one JSON value, nested no \
                 deeper than its parser reads)",
            );
        }
        if json.is_some_and(|json| !json.is_object()) {
            return refused("is not a JSON object");
        }
    }
    let object = json.and_then(Value::as_object)?;
    if object.get("model").is_some_and(|model| !model.is_string()) {
        return refused("names a model that is not a string");
    }
    if let (Some((Some(path_model), _)), Some(body_model)) = (
        genai_path_model_and_verb(route),
        object.get("model").and_then(Value::as_str),
    ) {
        let body_clean = strip_models_prefix(body_model);
        if !body_clean.is_empty() && body_clean != path_model {
            return refused("names a different model in its body than in its path");
        }
    }
    match model_members(&request.body) {
        (0 | 1, 0) => None,
        (_, 0) => refused("names its model more than once"),
        _ => refused(
            "has a member named model in another letter case, which some parsers read as the \
             model",
        ),
    }
}

/// Of what the harness sent, the request headers a control-plane backend
/// is sent: the body's content type, `Accept`, the user agent, the
/// APIs' own version, beta and idempotency headers. Nothing else of the
/// harness's reaches a control plane, which reads some headers as who is
/// calling (an IAP assertion, `X-Forwarded-For`, a cookie, its own
/// attribution headers): the gateway speaks for the call
/// (`docs/model-gateway.md`, "What is sent").
pub(crate) const CONTROL_PLANE_REQUEST_HEADERS: &[&str] = &[
    "content-type",
    "accept",
    "user-agent",
    "anthropic-version",
    "anthropic-beta",
    "openai-beta",
    "idempotency-key",
];

/// Whether a control-plane backend is sent the harness's header `name`.
fn to_control_plane(name: &str) -> bool {
    CONTROL_PLANE_REQUEST_HEADERS
        .iter()
        .any(|allowed| name.eq_ignore_ascii_case(allowed))
}

/// Of a control-plane backend's answer, the response headers the harness
/// gets: what its SDK reads from an answer (the body's content type,
/// cache control, when and whether to retry, the provider's request id
/// and rate-limit headers). Nothing else is relayed: no cookie, location,
/// link, server or the control plane's own headers.
pub(crate) const CONTROL_PLANE_RESPONSE_HEADERS: &[&str] = &[
    "content-type",
    "cache-control",
    "retry-after",
    "retry-after-ms",
    "x-should-retry",
    "request-id",
    "x-request-id",
];

/// Prefixes of the provider rate-limit headers a control-plane backend's
/// answer may relay.
pub(crate) const CONTROL_PLANE_RESPONSE_PREFIXES: &[&str] =
    &["anthropic-ratelimit-", "x-ratelimit-", "x-codex-"];

/// Whether the harness gets a control-plane backend's response header
/// `name`.
fn from_control_plane(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    CONTROL_PLANE_RESPONSE_HEADERS.contains(&name.as_str())
        || CONTROL_PLANE_RESPONSE_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
}

/// What the gateway tells a control-plane backend about a call: the id of
/// the call's usage record, the branch, turn and harness as tags, and the
/// turn's trace context. Made once per call; a plain backend is sent none
/// of it.
pub(crate) struct Attribution {
    /// `X-Client-Request-Id`: the [`UsageRecord::id`] the call is stored
    /// under.
    pub client_request_id: String,
    /// `X-AIPlex-Tags`, when any tag fits.
    pub tags: Option<String>,
    /// `traceparent`, when the turn has a well-formed one.
    pub traceparent: Option<String>,
}

/// The header a control-plane backend is sent the call's id in.
pub(crate) const CLIENT_REQUEST_ID: &str = "X-Client-Request-Id";
/// The header a control-plane backend is sent the tags in.
pub(crate) const TAGS: &str = "X-AIPlex-Tags";
/// The header a control-plane backend is sent the trace context in.
pub(crate) const TRACEPARENT: &str = "traceparent";
/// The response header carrying the control plane's id of the call.
pub(crate) const UPSTREAM_REQUEST_ID: &str = "X-Aiplex-Request-Id";
/// The response header carrying the control plane's code for a refusal
/// it made itself; its presence makes the answer final.
pub(crate) const UPSTREAM_ERROR_CODE: &str = "X-Aiplex-Error-Code";
/// The longest `X-AIPlex-Tags` value, in bytes.
const MAX_TAGS: usize = 512;
/// The longest tag value, in characters.
const MAX_TAG_VALUE: usize = 64;

impl Attribution {
    /// The call's attribution for `state`'s turn, with a fresh id.
    fn new(state: &TurnState) -> Result<Attribution, String> {
        let id = keys::random_id().map_err(|e| format!("could not make the call's id: {e}"))?;
        if !request_id_ok(&id) {
            return Err(format!("could not make the call's id: {id:?} is not one"));
        }
        Ok(Attribution {
            client_request_id: id,
            tags: turn_tags(state),
            traceparent: state.trace_parent.clone().filter(|t| traceparent_ok(t)),
        })
    }
}

/// Optional correlation tags attached to `X-AIPlex-Tags` beside `by_branch`,
/// `by_turn`, and `by_harness`.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SkillTags<'a> {
    pub dag: Option<&'a str>,
    pub skill_set: Option<&'a str>,
    pub skills: Option<&'a str>,
    pub sj_run: Option<&'a str>,
}

/// Build `X-AIPlex-Tags` for `state`, merging `by_branch`, `by_turn`,
/// `by_harness`, optional `by_dag`, optional `by_skill_set` / `by_skills`,
/// optional Straitjacket `sj_run`, and configured `[models] tags` (with
/// built-in `by_*` and `sj_run` keys winning).
fn turn_tags(state: &TurnState) -> Option<String> {
    let sj_run = crate::context_sidecar::active_run_id();
    tags_with_skills(
        &state.by_branch,
        state.turn,
        &state.harness,
        SkillTags {
            dag: state.by_dag.as_deref(),
            skill_set: state.by_skill_set.as_deref(),
            skills: state.by_skills.as_deref(),
            sj_run: sj_run.as_deref(),
        },
        &state.gateway.tags,
    )
}

/// Whether `id` is a request id both sides keep: 1 to 128 of
/// `A-Z a-z 0-9 - _ . :`, excluding `.` and `..` dot-segments.
pub(crate) fn request_id_ok(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && !matches!(id, "." | "..")
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
}

/// Whether `code` is a control plane's error code: 1 to 64 of `A-Z 0-9 _`.
pub(crate) fn error_code_ok(code: &str) -> bool {
    (1..=64).contains(&code.len())
        && code
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

/// Whether every byte in `value` is allowed in an AIPlex tag value:
/// `A-Z a-z 0-9 _ . : / @ + ( ) -` and space.
fn tag_chars_ok(value: &str) -> bool {
    value.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'_' | b'.' | b':' | b'/' | b'@' | b'+' | b'(' | b')' | b'-' | b' '
            )
    })
}

/// Whether `value` fits a tag: 1 to 64 of
/// `A-Z a-z 0-9 _ . : / @ + ( ) -` and space, and not whitespace-only.
fn tag_value_ok(value: &str) -> bool {
    (1..=MAX_TAG_VALUE).contains(&value.len()) && !value.trim().is_empty() && tag_chars_ok(value)
}

/// Fit a branch or DAG name into [`MAX_TAG_VALUE`] (64) bytes without
/// silently dropping it: values longer than 64 bytes that use only valid
/// tag characters are shortened to `<prefix>-<8-char sha256 suffix>`.
/// Values containing invalid characters or only whitespace are left untouched
/// so [`tag_value_ok`] rejects them.
fn fit_tag_name(value: &str) -> String {
    if value.len() <= MAX_TAG_VALUE || value.trim().is_empty() || !tag_chars_ok(value) {
        return value.to_owned();
    }
    use sha2::{Digest, Sha256};
    let hash = hex::encode(Sha256::digest(value.as_bytes()));
    let suffix = &hash[..8];
    let prefix = value[..(MAX_TAG_VALUE - 9)].trim_end();
    format!("{prefix}-{suffix}")
}

/// Fit a `+`-delimited `by_skills` list (`aiplex:s00+aiplex:s01+...`) into
/// [`MAX_TAG_VALUE`] (64) bytes cleanly on whole `+` skill boundaries so
/// downstream ledger ingestion never sees half-sliced or `+-<hash>` skill IDs.
fn fit_skills_tag(value: &str) -> String {
    if value.len() <= MAX_TAG_VALUE || value.trim().is_empty() || !tag_chars_ok(value) {
        return value.to_owned();
    }
    let mut out = String::new();
    for item in value.split('+').filter(|s| !s.is_empty()) {
        if item.len() > MAX_TAG_VALUE {
            continue;
        }
        let next_len = if out.is_empty() {
            item.len()
        } else {
            out.len() + 1 + item.len()
        };
        if next_len > MAX_TAG_VALUE {
            continue;
        }
        if !out.is_empty() {
            out.push('+');
        }
        out.push_str(item);
    }
    out
}

/// Full `X-AIPlex-Tags` formatter including `by_dag`, `sj_run`, and custom
/// `[models] tags`.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn tags_full(
    branch: &str,
    turn: u32,
    harness: &str,
    dag: Option<&str>,
    sj_run: Option<&str>,
    extra: &std::collections::BTreeMap<String, String>,
) -> Option<String> {
    tags_with_skills(
        branch,
        turn,
        harness,
        SkillTags {
            dag,
            sj_run,
            ..SkillTags::default()
        },
        extra,
    )
}

/// Full `X-AIPlex-Tags` formatter including `by_dag`, `by_skill_set`,
/// `by_skills`, `sj_run`, and custom `[models] tags`.
pub(crate) fn tags_with_skills(
    branch: &str,
    turn: u32,
    harness: &str,
    optional: SkillTags<'_>,
    extra: &std::collections::BTreeMap<String, String>,
) -> Option<String> {
    let branch = fit_tag_name(branch);
    let turn = turn.to_string();
    let dag = optional
        .dag
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(fit_tag_name);
    let skill_set = optional
        .skill_set
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(fit_tag_name);
    let skills = optional
        .skills
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(fit_skills_tag)
        .filter(|s| !s.is_empty());
    let sj = optional
        .sj_run
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(fit_tag_name);
    let mut pairs: Vec<(&str, &str)> = vec![
        ("by_branch", branch.as_str()),
        ("by_turn", turn.as_str()),
        ("by_harness", harness),
    ];
    if let Some(dag) = dag.as_deref() {
        pairs.push(("by_dag", dag));
    }
    if let Some(skill_set) = skill_set.as_deref() {
        pairs.push(("by_skill_set", skill_set));
    }
    if let Some(skills) = skills.as_deref() {
        pairs.push(("by_skills", skills));
    }
    if let Some(sj) = sj.as_deref() {
        pairs.push(("sj_run", sj));
    }
    for (k, v) in extra {
        if !k.starts_with("by_") && k != "sj_run" {
            pairs.push((k.as_str(), v.as_str()));
        }
    }
    fit_tags(&pairs)
}

/// `by_branch=<branch>,by_turn=<turn>,by_harness=<harness>` (plus optional
/// `by_dag=<root>`): branch/dag names longer than 64 bytes are safely
/// shortened with a deterministic hash suffix; invalid or whitespace-only
/// values are omitted with their key, and keys are dropped from the end until
/// at most 8 pairs and at most 512 bytes remain. `None` when no tag is left.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn tags_with_dag(
    branch: &str,
    turn: u32,
    harness: &str,
    dag: Option<&str>,
) -> Option<String> {
    tags_full(
        branch,
        turn,
        harness,
        dag,
        None,
        &std::collections::BTreeMap::new(),
    )
}

#[cfg(test)]
pub(crate) fn tags(branch: &str, turn: u32, harness: &str) -> Option<String> {
    tags_with_dag(branch, turn, harness, None)
}

/// Maximum number of `key=value` pairs AIPlex's `usageledger.MaxTags` accepts.
const MAX_TAG_PAIRS: usize = 8;

/// `key=value` pairs joined by commas, under [`tags_with_dag`]'s rules.
fn fit_tags(pairs: &[(&str, &str)]) -> Option<String> {
    let mut parts: Vec<String> = pairs
        .iter()
        .filter(|(_, value)| tag_value_ok(value))
        .map(|(key, value)| format!("{key}={value}"))
        .collect();
    while parts.len() > MAX_TAG_PAIRS || parts.join(",").len() > MAX_TAGS {
        parts.pop();
    }
    (!parts.is_empty()).then(|| parts.join(","))
}

/// Whether `value` is a W3C `traceparent` of version `00`: lowercase hex,
/// a trace id and a span id that are not all zeros, and flags.
pub(crate) fn traceparent_ok(value: &str) -> bool {
    let hex = |part: &str, len: usize| {
        part.len() == len
            && part
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    };
    let parts: Vec<&str> = value.split('-').collect();
    match parts.as_slice() {
        [version, trace, span, flags] => {
            *version == "00"
                && hex(trace, 32)
                && hex(span, 16)
                && hex(flags, 2)
                && trace.bytes().any(|b| b != b'0')
                && span.bytes().any(|b| b != b'0')
        }
        _ => false,
    }
}

/// The headers `backend` is sent: what the harness sent, without its
/// credentials, hop-by-hop headers and `Accept-Encoding`, then
/// `Accept-Encoding: identity` and the backend's key. A control-plane
/// backend is sent only the harness's headers that
/// [`CONTROL_PLANE_REQUEST_HEADERS`] names, takes its key as a bearer token
/// whatever its API (except `auth = "token-proxy"`, where the loopback
/// token-proxy injects the upstream bearer itself), and is sent `attribution`.
fn upstream_headers(
    request: &Request,
    backend: &Backend,
    key: &str,
    attribution: &Attribution,
) -> Vec<(String, String)> {
    let governed = backend.control_plane.is_some();
    let mut headers: Vec<(String, String)> = request
        .headers
        .iter()
        .filter(|(n, v)| match governed {
            true => to_control_plane(n) && v.len() <= MAX_RELAYED_VALUE,
            false => !dropped(n),
        })
        .cloned()
        .collect();
    // Plain bytes, so usage can be read from them.
    headers.push(("Accept-Encoding".into(), "identity".into()));
    let bearer = ("Authorization".to_owned(), format!("Bearer {key}"));
    if backend.auth != Some(super::BackendAuth::TokenProxy) {
        match (backend.api, backend.header.as_deref()) {
            _ if governed => headers.push(bearer),
            (Api::Anthropic, _) => headers.push(("x-api-key".into(), key.to_owned())),
            (Api::Genai, _) => headers.push(("x-goog-api-key".into(), key.to_owned())),
            (_, None) => headers.push(bearer),
            (_, Some(header)) if header.eq_ignore_ascii_case("authorization") => {
                headers.push(bearer)
            }
            (_, Some(header)) => headers.push((header.to_owned(), key.to_owned())),
        }
    }
    if governed {
        headers.push((
            CLIENT_REQUEST_ID.to_owned(),
            attribution.client_request_id.clone(),
        ));
        if let Some(tags) = &attribution.tags {
            headers.push((TAGS.to_owned(), tags.clone()));
        }
        if let Some(traceparent) = &attribution.traceparent {
            headers.push((TRACEPARENT.to_owned(), traceparent.clone()));
        }
    }
    headers
}

/// The last backend that failed a call: its answer, the body kept of it,
/// the backend, the model it was asked for when translated, its verdict,
/// why its answer is withheld if it is, and the key it was sent.
type Failed<'a> = (
    upstream::Response,
    Vec<u8>,
    &'a Backend,
    Option<String>,
    Verdict,
    Option<String>,
    String,
);

/// The backend that answered a call: its answer, the backend, the model it
/// was asked for when translated, whether Gemini's signatures are kept from
/// it, its verdict, and the key it was sent.
type Answered<'a> = (
    upstream::Response,
    &'a Backend,
    Option<String>,
    bool,
    Verdict,
    String,
);

/// What a control-plane backend's answer says of itself.
#[derive(Debug, Default, PartialEq)]
struct Verdict {
    /// Its id of the call, when well formed.
    request_id: Option<String>,
    /// Its code for a refusal it made, when well formed.
    error_code: Option<String>,
    /// Whether the answer carries an error-code header at all: then it is
    /// the control plane's decision, final, whatever the code says.
    decided: bool,
}

impl Verdict {
    /// What `response` from `backend` says; nothing for a plain backend.
    fn of(backend: &Backend, headers: &[(String, String)]) -> Verdict {
        if backend.control_plane.is_none() {
            return Verdict::default();
        }
        let first = |name: &str| {
            headers
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.trim())
        };
        Verdict {
            request_id: first(UPSTREAM_REQUEST_ID)
                .filter(|v| request_id_ok(v))
                .map(str::to_owned),
            error_code: first(UPSTREAM_ERROR_CODE)
                .filter(|v| error_code_ok(v))
                .map(str::to_owned),
            decided: first(UPSTREAM_ERROR_CODE).is_some(),
        }
    }

    /// What the call's event records of it.
    fn record(&self, plane: ControlPlane, attribution: &Attribution) -> Box<ControlPlaneCall> {
        Box::new(ControlPlaneCall {
            plane,
            call_id: attribution.client_request_id.clone(),
            request_id: self.request_id.clone(),
            error_code: self.error_code.clone(),
        })
    }

    /// The call's reason when the control plane refused it.
    fn reason(&self, backend: &Backend) -> String {
        let plane = backend.control_plane.unwrap_or(ControlPlane::Aiplex);
        match &self.error_code {
            Some(code) => format!("refused by {plane} ({code})"),
            None => format!("refused by {plane} (an error code that is not one)"),
        }
    }
}

/// Ask an OpenAI chat stream for its usage in its last chunk, which it
/// sends only when asked.
fn with_stream_usage(api: Api, path: &str, json: &mut Value) -> bool {
    let chat = path
        .split('?')
        .next()
        .unwrap_or("")
        .ends_with("/chat/completions");
    if api != Api::Openai || !chat || json.get("stream") != Some(&Value::Bool(true)) {
        return false;
    }
    let Some(object) = json.as_object_mut() else {
        return false;
    };
    let options = object.entry("stream_options").or_insert_with(|| json!({}));
    match options.as_object_mut() {
        Some(options) if !options.contains_key("include_usage") => {
            options.insert("include_usage".into(), Value::Bool(true));
            true
        }
        _ => false,
    }
}

/// The next request, or `None` once the harness is answered: nothing sent,
/// or a request the wire codec refuses, which gets a 400 and no more.
fn take_request(reader: &mut BufReader<TcpStream>, out: &mut TcpStream) -> Option<Request> {
    match read_request(reader, out) {
        Ok(request) => request,
        Err(why) => {
            refuse(out, Api::Generic, 400, "bad_request", &why, &[]);
            None
        }
    }
}

fn origin_of_url(raw: &str) -> Result<String, String> {
    let parsed = Target::parse(raw)?;
    let host = if parsed.host.contains(':') {
        format!("[{}]", parsed.host)
    } else {
        parsed.host
    };
    let scheme = if parsed.tls { "https" } else { "http" };
    Ok(format!("{scheme}://{host}:{}", parsed.port))
}

fn handle_otlp(out: &mut TcpStream, state: &TurnState, request: Request, signal: &str) {
    let Some(tel) = &state.gateway.telemetry else {
        refuse(
            out,
            Api::Generic,
            404,
            "not_found",
            "Branchyard's model gateway has no [models.telemetry] receiver configured",
            &[],
        );
        return;
    };
    if request.method != "POST" {
        refuse(
            out,
            Api::Generic,
            405,
            "bad_request",
            "Branchyard's model gateway: /otlp/v1/* accepts POST only",
            &[],
        );
        return;
    }
    let (stripped_target, query_key) = match strip_and_extract_query_key(&request.target) {
        Ok(pair) => pair,
        Err(why) => {
            refuse(
                out,
                Api::Generic,
                401,
                "unauthorized",
                &format!("Branchyard's model gateway: {why}"),
                &[],
            );
            return;
        }
    };
    let hdr_tok = presented(&request);
    if let (Some(h), Some(q)) = (hdr_tok, query_key.as_deref()) {
        if !same(h, q) {
            refuse(
                out,
                Api::Generic,
                401,
                "unauthorized",
                "Branchyard's model gateway: conflicting credentials in header and query",
                &[],
            );
            return;
        }
    }
    if let Err(why) = authorize(state, hdr_tok) {
        refuse(
            out,
            Api::Generic,
            401,
            "unauthorized",
            &format!("Branchyard's model gateway: {why}"),
            &[],
        );
        return;
    }
    let backend = if tel.endpoint.is_none() {
        tel.backend
            .as_deref()
            .and_then(|name| state.gateway.backend(name))
    } else {
        None
    };
    let (origin, mut key) = match backend {
        Some(b) if b.auth == Some(super::BackendAuth::TokenProxy) => {
            match state.gateway.resolve_token_proxy(b) {
                Ok((orig, _)) => (orig, None),
                Err(why) => {
                    refuse(
                        out,
                        Api::Generic,
                        502,
                        "failed",
                        &format!("Branchyard's model gateway: {why}"),
                        &[],
                    );
                    return;
                }
            }
        }
        Some(b) => {
            let orig = match origin_of_url(&b.url) {
                Ok(orig) => orig,
                Err(why) => {
                    refuse(
                        out,
                        Api::Generic,
                        502,
                        "failed",
                        &format!("Branchyard's model gateway: {}: {why}", b.name),
                        &[],
                    );
                    return;
                }
            };
            let resolved_key = match &b.audience {
                Some(aud) => state.signed_token(aud),
                None => state.gateway.read_backend_key(b),
            };
            match resolved_key {
                Ok(tok) => {
                    if b.control_plane.is_none() && state.gateway.token_held_by(&tok).is_some() {
                        refuse(
                            out,
                            Api::Generic,
                            502,
                            "failed",
                            &format!(
                                "Branchyard's model gateway: {}: its key is not one it may be sent",
                                b.name
                            ),
                            &[],
                        );
                        return;
                    }
                    if b.control_plane.is_some() && tok.chars().count() < MIN_CONTROL_PLANE_KEY {
                        refuse(
                            out,
                            Api::Generic,
                            502,
                            "failed",
                            &format!(
                                "Branchyard's model gateway: {}: its key is shorter than \
                                 {MIN_CONTROL_PLANE_KEY} characters",
                                b.name
                            ),
                            &[],
                        );
                        return;
                    }
                    (orig, Some(tok))
                }
                Err(why) => {
                    refuse(
                        out,
                        Api::Generic,
                        502,
                        "failed",
                        &format!("Branchyard's model gateway: {}: {why}", b.name),
                        &[],
                    );
                    return;
                }
            }
        }
        None => (String::new(), None),
    };
    let base_raw = tel
        .endpoint
        .as_deref()
        .unwrap_or(origin.as_str())
        .trim_end_matches('/');
    let target = match Target::parse(base_raw) {
        Ok(t) => t,
        Err(why) => {
            refuse(
                out,
                Api::Generic,
                502,
                "failed",
                &format!("Branchyard's model gateway: invalid telemetry endpoint: {why}"),
                &[],
            );
            return;
        }
    };
    let query_suffix = stripped_target
        .split_once('?')
        .map_or(String::new(), |(_, q)| format!("?{q}"));
    let send_path = if tel.endpoint.is_some() {
        if target.prefix.ends_with("/v1") {
            format!("/{signal}{query_suffix}")
        } else {
            format!("/v1/{signal}{query_suffix}")
        }
    } else {
        format!("/otlp/v1/{signal}{query_suffix}")
    };
    let attach_bearer = tel.endpoint.is_none();
    let build_otlp_headers = |bearer_key: Option<&str>| -> Vec<(String, String)> {
        let mut h: Vec<(String, String)> = request
            .headers
            .iter()
            .filter(|(n, v)| {
                v.len() <= MAX_RELAYED_VALUE
                    && matches!(
                        n.to_ascii_lowercase().as_str(),
                        "content-type" | "content-encoding" | "user-agent" | "accept"
                    )
            })
            .cloned()
            .collect();
        h.push(("Accept-Encoding".into(), "identity".into()));
        if attach_bearer {
            if let Some(k) = bearer_key {
                h.push(("Authorization".into(), format!("Bearer {k}")));
            }
        }
        if let Some(tags) = turn_tags(state) {
            h.push((TAGS.to_owned(), tags));
        }
        let tp = request
            .header("traceparent")
            .filter(|t| traceparent_ok(t))
            .map(str::to_owned)
            .or_else(|| state.trace_parent.clone().filter(|t| traceparent_ok(t)));
        if let Some(tp) = tp {
            h.push((TRACEPARENT.to_owned(), tp));
        }
        h
    };
    let headers = build_otlp_headers(key.as_deref());
    let mut sent =
        state
            .gateway
            .transport
            .send(&target, "POST", &send_path, &headers, &request.body);
    if matches!(&sent, Ok(resp) if resp.status == 401) {
        if let Some(b) = backend.filter(|b| matches!(b.key, Some(super::KeySource::Command(_)))) {
            state.gateway.invalidate_backend_key(&b.name);
            if let Ok(fresh) = state.gateway.read_backend_key(b) {
                let leak =
                    b.control_plane.is_none() && state.gateway.token_held_by(&fresh).is_some();
                if !leak
                    && (b.control_plane.is_none() || fresh.chars().count() >= MIN_CONTROL_PLANE_KEY)
                {
                    let retry_headers = build_otlp_headers(Some(&fresh));
                    key = Some(fresh);
                    sent = state.gateway.transport.send(
                        &target,
                        "POST",
                        &send_path,
                        &retry_headers,
                        &request.body,
                    );
                }
            }
        }
    }
    let mut response = match sent {
        Ok(resp) => resp,
        Err(why) => {
            refuse(
                out,
                Api::Generic,
                502,
                "failed",
                &format!("Branchyard's model gateway: OTLP forward failed: {why:?}"),
                &[],
            );
            return;
        }
    };
    let check_key = key.as_deref().unwrap_or("");
    let (whole, withheld) = match encoded(&response.headers) {
        Some(coding) => (Vec::new(), Some(encoded_why(&coding))),
        None => read_checked(&mut response, check_key, state.gateway.transport.quiet()),
    };
    if let Some(why) = withheld {
        let status = if response.status < 400 {
            502
        } else {
            response.status
        };
        refuse(
            out,
            Api::Generic,
            status,
            "failed",
            &format!("Branchyard's model gateway: {why}"),
            &[],
        );
        return;
    }
    let mut out_headers = Vec::new();
    if let Some(ct) = response
        .header("content-type")
        .filter(|v| media_type_ok(v) && (check_key.is_empty() || !v.contains(check_key)))
    {
        out_headers.push(("Content-Type".to_owned(), ct.to_owned()));
    }
    let no_body = matches!(response.status, 204 | 304);
    best_effort(
        "send OTLP response head",
        write_head_parts(
            out,
            response.status,
            &response.reason,
            &out_headers,
            no_body,
        ),
    );
    if !no_body {
        if !whole.is_empty() {
            best_effort("send OTLP response body", wire::write_chunk(out, &whole));
        }
        best_effort("end OTLP response", out.write_all(wire::LAST_CHUNK));
    }
    best_effort("flush OTLP response", out.flush());
}

fn handle(stream: TcpStream, state: &TurnState) {
    let started = Instant::now();
    let Ok(mut out) = stream.try_clone() else {
        return;
    };
    best_effort(
        "restore the stream's read timeout",
        stream.set_read_timeout(Some(Duration::from_secs(300))),
    );
    let mut reader = BufReader::new(stream);
    let Some(request) = take_request(&mut reader, &mut out) else {
        return;
    };
    if let Some(signal) = otlp_signal(&request.target) {
        if state.gateway.telemetry.is_some() {
            handle_otlp(&mut out, state, request, signal);
            return;
        }
    }
    let Some((api, raw_path, named)) = route(&request.target) else {
        refuse(
            &mut out,
            Api::Generic,
            404,
            "not_found",
            "Branchyard's model gateway serves /anthropic, /openai, /genai, /google-businessaicode and /backends/<name>",
            &[],
        );
        return;
    };
    let mut call = ModelCall {
        model: String::new(),
        api,
        decision: String::new(),
        backend: None,
        reason: None,
        status: 0,
        translated: None,
        tokens: None,
        usage_state: UsageState::Reported,
        cost_usd: None,
        latency_ms: 0,
        streamed: false,
        failed_over: Vec::new(),
        interception: None,
        audit_file: None,
        control_plane: None,
        retry_after: None,
        aiplex_error_code: None,
        aiplex_request_id: None,
    };
    let done = |call: &mut ModelCall, decision: &str, status: u16, reason: Option<String>| {
        if let Some(plane) = &call.control_plane {
            if call.aiplex_request_id.is_none() {
                call.aiplex_request_id.clone_from(&plane.request_id);
            }
            if call.aiplex_error_code.is_none() {
                call.aiplex_error_code.clone_from(&plane.error_code);
            }
        }
        call.decision = decision.to_owned();
        call.status = status;
        call.reason = reason;
        call.latency_ms = started.elapsed().as_millis() as u64;
        record(state, call);
    };
    let (path, query_key) = match strip_and_extract_query_key(&raw_path) {
        Ok(pair) => pair,
        Err(why) => {
            done(&mut call, "unauthorized", 401, Some(why.clone()));
            refuse(
                &mut out,
                api,
                401,
                "unauthorized",
                &format!("Branchyard's model gateway: {why}"),
                &[],
            );
            return;
        }
    };
    let mut json: Option<Value> = match request.body.is_empty() {
        true => None,
        false => serde_json::from_slice(&request.body).ok(),
    };
    // A JSON body the gateway cannot read could name a model it cannot
    // check: refused, never forwarded. With a control plane configured it is
    // refused later, after the turn's token and the route list (`handle`'s
    // order there is the integration's): by the route list on a path that
    // is not a route, else by the body rule ([`unread_body`]) or as a GET
    // with a body.
    let says_json = request
        .header("content-type")
        .is_some_and(|t| t.to_ascii_lowercase().contains("json"));
    if says_json && !request.body.is_empty() && json.is_none() && !state.gateway.has_control_plane()
    {
        refuse(
            &mut out,
            api,
            400,
            "bad_request",
            "Branchyard's model gateway: the request body is not JSON",
            &[],
        );
        return;
    }
    call.model = extract_request_model(api, &path, json.as_ref());
    // The token, then its model scope.
    let hdr_tok = presented(&request);
    if let (Some(h), Some(q)) = (hdr_tok, query_key.as_deref()) {
        if !same(h, q) {
            let why = "conflicting credentials in header and query".to_owned();
            done(&mut call, "unauthorized", 401, Some(why.clone()));
            refuse(
                &mut out,
                api,
                401,
                "unauthorized",
                &format!("Branchyard's model gateway: {why}"),
                &[],
            );
            return;
        }
    }
    let q_tok = if matches!(api, Api::Genai | Api::BusinessAiCode) {
        query_key.as_deref()
    } else {
        None
    };
    let effective_tok = hdr_tok.or(q_tok);
    let allowed = match authorize(state, effective_tok) {
        Ok(models) => models,
        Err(why) => {
            done(&mut call, "unauthorized", 401, Some(why.clone()));
            refuse(
                &mut out,
                api,
                401,
                "unauthorized",
                &format!("Branchyard's model gateway: {why}"),
                &[],
            );
            return;
        }
    };
    // Beside a control plane, a plain backend is sent only what a route
    // names for it, on the listed routes; everything else is the control
    // plane's or nobody's. So this much is settled here, after the turn's
    // token and before anything is planned, counted, minted or sent,
    // whichever backend would have taken the request.
    if state.gateway.has_control_plane() {
        let refusal = match &named {
            // The pass-through path is closed: it would carry whatever the
            // harness sent to one backend, under no route. Every name gets
            // the answer of a name that is not there; the event has the
            // reason, which is the operator's.
            Some(name) => {
                let why = match state.gateway.backend(name) {
                    Some(_) => format!(
                        "the pass-through path is closed while a control plane is configured: \
                         {name} is not reached by it"
                    ),
                    None => format!("no backend {name}"),
                };
                Some((404, "failed", "failed", why, format!("no backend {name}")))
            }
            // One list of routes, for both kinds of backend (or an explicit
            // `allowed_routes` extension on a backend of `api`).
            None if !gateway_allows_route(&state.gateway, api, &request.method, &path) => {
                let why = not_a_listed_route(api, &request.method, &path);
                Some((403, "denied", "denied", why.clone(), why))
            }
            // Listed GETs take no body: with one a GET could smuggle a model.
            None if request.method == "GET" && !request.body.is_empty() => {
                let why = "a GET with a body is not sent on while a control plane is configured"
                    .to_owned();
                Some((400, "failed", "bad_request", why.clone(), why))
            }
            None => None,
        };
        if let Some((status, decision, kind, why, told)) = refusal {
            done(&mut call, decision, status, Some(why));
            refuse(
                &mut out,
                api,
                status,
                kind,
                &format!("Branchyard's model gateway: {told}"),
                &[],
            );
            return;
        }
        // A request whose body is JSON by its API's definition is routed
        // only when the gateway read it as its backend will: the turn's
        // scope and the routes go by the model it names.
        if let Some(why) = unread_body(&request, &path, json.as_ref()) {
            done(&mut call, "failed", 400, Some(why.clone()));
            refuse(
                &mut out,
                api,
                400,
                "bad_request",
                &format!("Branchyard's model gateway: {why}"),
                &[],
            );
            return;
        }
    }
    if let Some(why) = unread_genai_body(api, &request, &path, json.as_ref()) {
        done(&mut call, "failed", 400, Some(why.clone()));
        refuse(
            &mut out,
            api,
            400,
            "bad_request",
            &format!("Branchyard's model gateway: {why}"),
            &[],
        );
        return;
    }
    let route_no_query = path.split_once('?').map_or(path.as_str(), |(p, _)| p);
    let access = branchyard_provision::models::ModelAccess { allow: allowed };
    let model_for_access = call.model.trim();
    if (!model_for_access.is_empty() || is_json_route(&request.method, route_no_query))
        && !access.allows(model_for_access)
    {
        let shown_model = if model_for_access.is_empty() {
            "(no model)"
        } else {
            &call.model
        };
        let why = format!("the turn may not call {shown_model} (it may call {access})");
        done(&mut call, "denied", 403, Some(why.clone()));
        refuse(
            &mut out,
            api,
            403,
            "denied",
            &format!("Branchyard's model gateway: {why}"),
            &[],
        );
        return;
    }
    // Budgets, before anything is spent.
    if let Err(why) = within_budgets(state, &call.model) {
        done(&mut call, "budget", 403, Some(why.clone()));
        refuse(
            &mut out,
            api,
            403,
            "budget",
            &format!("Branchyard's model gateway: {why}"),
            &[],
        );
        return;
    }
    // Backends, and the route's rate limit.
    let gateway = &state.gateway;
    let blank = match gateway.has_control_plane() {
        true => call.model.trim().is_empty(),
        false => call.model.is_empty(),
    };
    let model = (!blank).then_some(call.model.as_str());
    let listing = is_model_listing(api, &request.method, &path);
    let model_less_rpc = blank && is_model_less_control_rpc(api, &request.method, &path);
    let (index, raw_order): (Option<usize>, Vec<&Backend>) = match &named {
        Some(name) => (None, gateway.backend(name).into_iter().collect()),
        None => gateway.plan(api, model, listing),
    };
    let had_candidates = !raw_order.is_empty();
    let order: Vec<&Backend> = raw_order
        .into_iter()
        .filter(|b| backend_allows_route(gateway, b, api, &request.method, &path))
        .collect();
    if had_candidates && order.is_empty() {
        let why = format!(
            "{} is not in allowed_routes for the candidate backend(s)",
            shown_request(&request.method, &path)
        );
        done(&mut call, "denied", 403, Some(why.clone()));
        refuse(
            &mut out,
            api,
            403,
            "denied",
            &format!("Branchyard's model gateway: {why}"),
            &[],
        );
        return;
    }
    if let Some(model) = model {
        let governed = gateway
            .governed_by(model)
            .filter(|_| !order.iter().any(|b| b.control_plane.is_some()));
        if let Some((pattern, planes)) = governed {
            let why = format!(
                "the route {pattern:?} matches {model} and names the control-plane backend{} \
                 {}, and none of them takes this request (it speaks the {api} API); it is not \
                 sent to a plain backend instead: put a route for {model} before that one, or \
                 give that route an AIPlex backend of the {api} API",
                if planes.len() == 1 { "" } else { "s" },
                planes.join(", "),
            );
            let told = format!(
                "Branchyard's model gateway: the route for {model} has no backend that takes \
                 this request, and it is not sent to another"
            );
            done(&mut call, "failed", 404, Some(why));
            refuse(&mut out, api, 404, "failed", &told, &[]);
            return;
        }
    }
    if order.is_empty() {
        let (why, told) = match (&named, model) {
            (Some(name), _) => (format!("no backend {name}"), format!("no backend {name}")),
            (None, Some(model)) if gateway.has_control_plane() && !listing => (
                format!(
                    "no route that can take a request in the {api} API names {model}{}, and \
                     beside a control plane a model no route names is an AIPlex backend's, of \
                     which this API has none, so the request is sent nowhere: add a route for \
                     {model}; a last route with model = \"*\" that names a plain backend \
                     sends it everything no earlier route names",
                    match gateway.named_elsewhere(model) {
                        Some((pattern, apis)) => format!(
                            " (the route {pattern:?} names it for a request in the {} API)",
                            apis.iter()
                                .map(Api::as_str)
                                .collect::<Vec<_>>()
                                .join(" or ")
                        ),
                        None => String::new(),
                    }
                ),
                format!(
                    "no route that can take this request names {model}, and it is not sent to \
                     a backend no route names for it"
                ),
            ),
            (None, None) if gateway.has_control_plane() && !listing && !model_less_rpc => (
                format!(
                    "this request names no model, so no route can name it, and beside a \
                     control plane such a request is an AIPlex backend's; the {api} API has \
                     none, so it is sent nowhere: name a model that a route names for the \
                     {api} API, or give the {api} API an AIPlex backend"
                ),
                "this request names no model, and it is not sent to a backend no route names \
                 for it"
                    .to_owned(),
            ),
            (None, model) => {
                let why = format!(
                    "no backend serves the {api} API for {}",
                    model.unwrap_or("this request")
                );
                (why.clone(), why)
            }
        };
        done(&mut call, "failed", 404, Some(why));
        refuse(
            &mut out,
            api,
            404,
            "failed",
            &format!("Branchyard's model gateway: {told}"),
            &[],
        );
        return;
    }
    // Filter candidate backends against backend-narrowed and USD-only budget windows.
    let order = match filter_backends_within_budgets(
        state,
        api,
        &call.model,
        index,
        listing || model_less_rpc,
        order,
    ) {
        Ok(filtered) => filtered,
        Err(why) => {
            done(&mut call, "budget", 403, Some(why.clone()));
            refuse(
                &mut out,
                api,
                403,
                "budget",
                &format!("Branchyard's model gateway: {why}"),
                &[],
            );
            return;
        }
    };
    if let Some(index) = index {
        if let Err(seconds) = gateway.admit(index, now_ms()) {
            let why = format!(
                "the route for {} allows {} requests a minute",
                gateway.routes[index].model,
                gateway.routes[index].requests_per_minute.unwrap_or(0)
            );
            call.retry_after = Some(seconds as f64);
            done(&mut call, "rate_limited", 429, Some(why.clone()));
            refuse(
                &mut out,
                api,
                429,
                "rate_limited",
                &format!("Branchyard's model gateway: {why}"),
                &[("Retry-After", seconds.to_string())],
            );
            return;
        }
    }
    // The call's id, made before it is forwarded: a control-plane backend
    // is sent it, and the usage record is stored under it.
    let attribution = match Attribution::new(state) {
        Ok(attribution) => attribution,
        Err(why) => {
            done(&mut call, "failed", 500, Some(why.clone()));
            refuse(
                &mut out,
                api,
                500,
                "failed",
                &format!("Branchyard's model gateway: {why}"),
                &[],
            );
            return;
        }
    };
    // The request as the harness sent it, before the gateway changes it.
    let asked = Asked::new(&request.body, json.as_ref());
    let mut body = request.body.clone();
    if let Some(value) = json.as_mut() {
        if with_stream_usage(api, &path, value) {
            body = serde_json::to_vec(value).unwrap_or(body);
        }
    }
    // A route naming a backend model translates for a backend of another
    // API, asking it for that model.
    let backend_model = index
        .and_then(|i| gateway.routes.get(i))
        .and_then(|r| r.backend_model.clone());
    // The chat completion a Gemini backend is sent, made once for the call:
    // every Gemini backend of a call is sent the same one.
    let mut for_gemini: Option<Vec<u8>> = None;
    // Forward: the next backend on a refused connection, a 5xx or a 429,
    // unless a control plane decided: its refusal is the answer.
    let mut last: Option<Failed<'_>> = None;
    let mut answered: Option<Answered<'_>> = None;
    for backend in order {
        let is_token_proxy = backend.auth == Some(super::BackendAuth::TokenProxy);
        let (mut key, effective_url) = if is_token_proxy {
            match gateway.resolve_token_proxy(backend) {
                Ok((_, proxy_ap_url)) => (String::new(), proxy_ap_url),
                Err(why) => {
                    call.failed_over.push(format!("{}: {why}", backend.name));
                    continue;
                }
            }
        } else {
            let k = match (&backend.audience, &backend.key) {
                // A token the yard signs: made, or reused, for this call; if it
                // cannot be, the call fails here, sent nowhere.
                (Some(audience), _) => match state.signed_token(audience) {
                    Ok(token) => token,
                    Err(why) => {
                        let why = format!(
                            "{}: could not sign the token it is called with: {why}",
                            backend.name
                        );
                        done(&mut call, "failed", 502, Some(why.clone()));
                        refuse(
                            &mut out,
                            api,
                            502,
                            "failed",
                            &format!("Branchyard's model gateway: {why}"),
                            &[],
                        );
                        return;
                    }
                },
                (None, Some(_)) => match gateway.read_backend_key(backend) {
                    Ok(key) => key,
                    Err(why) => {
                        call.failed_over
                            .push(format!("{}: no key ({why})", backend.name));
                        continue;
                    }
                },
                (None, None) => {
                    call.failed_over
                        .push(format!("{}: no key configured", backend.name));
                    continue;
                }
            };
            (k, backend.url.clone())
        };
        if backend.control_plane.is_none() {
            // A plain backend is never sent a control plane's token: its
            // key may be read from a variable that holds a copy of it. The
            // message names the two backends, never the value.
            if let Some(plane) = gateway.token_held_by(&key) {
                call.failed_over.push(format!(
                    "{}{HOLDS_A_TOKEN}{plane}, which is sent only to that backend",
                    backend.name
                ));
                continue;
            }
        }
        if backend.control_plane.is_some() {
            // A key this short would be found in answers that do not hold
            // it; the message names the backend, never the value.
            if !is_token_proxy && key.chars().count() < MIN_CONTROL_PLANE_KEY {
                call.failed_over.push(format!(
                    "{}: its key is shorter than {MIN_CONTROL_PLANE_KEY} characters, too short \
                     for a control plane's token",
                    backend.name
                ));
                continue;
            }
            // A body the gateway did not read (it must read the model) is
            // never sent to a control plane.
            if let Some(coding) = encoded(&request.headers) {
                let why = format!(
                    "the request body is encoded ({coding}); a control-plane backend is sent \
                     only a body the gateway read"
                );
                done(&mut call, "failed", 400, Some(why.clone()));
                refuse(
                    &mut out,
                    api,
                    400,
                    "bad_request",
                    &format!("Branchyard's model gateway: {why}"),
                    &[],
                );
                return;
            }
        }
        let target = match Target::parse(&effective_url) {
            Ok(target) => target,
            Err(why) => {
                call.failed_over.push(format!("{}: {why}", backend.name));
                continue;
            }
        };
        // What this backend is sent: the request as it is (including native
        // GenAI over AIPlex Business AI Code), or translated for the API it speaks.
        let (send_path, send_body, as_model) =
            match api.accepts_from(backend.api, backend.control_plane.is_some()) {
                true => (path.clone(), body.clone(), None),
                false => {
                    let bridged = backend_model
                        .clone()
                        .filter(|_| api.translates_to(backend.api));
                    let Some(as_model) = bridged else {
                        call.failed_over.push(format!(
                            "{}: speaks the {} API, which a {api} request is not translated to",
                            backend.name, backend.api
                        ));
                        continue;
                    };
                    if !translate::translatable(&request.method, &path) {
                        call.failed_over.push(format!(
                            "{}: speaks the {} API, and {} {path} is not translated",
                            backend.name, backend.api, request.method
                        ));
                        continue;
                    }
                    let translated = json
                        .as_ref()
                        .ok_or_else(|| "the request has no JSON body".to_owned())
                        .and_then(|j| translate::request_to_chat(j, &as_model));
                    match translated {
                        Ok(chat) => (
                            translate::CHAT_PATH.to_owned(),
                            chat.to_string().into_bytes(),
                            Some(as_model),
                        ),
                        Err(why) => {
                            let why = format!(
                                "the request cannot be translated for {}: {why}",
                                backend.name
                            );
                            done(&mut call, "failed", 400, Some(why.clone()));
                            refuse(
                                &mut out,
                                api,
                                400,
                                "bad_request",
                                &format!("Branchyard's model gateway: {why}"),
                                &[],
                            );
                            return;
                        }
                    }
                }
            };
        // A backend's compatibility layer: its path, and for a chat
        // completion, its body, and its answer read for what to keep.
        let chat = gemini::is_chat(&send_path);
        let (send_path, send_body) = match backend.compat {
            Compat::Gemini => {
                let send_body = match chat {
                    true => for_gemini
                        .get_or_insert_with(|| {
                            for_gemini_backend(state, backend, &call.model, send_body)
                        })
                        .clone(),
                    false => send_body,
                };
                (gemini::path(&send_path), send_body)
            }
            Compat::Versioned => (gemini::path(&send_path), send_body),
            Compat::Off => (send_path, send_body),
        };
        let recording = backend.compat == Compat::Gemini && chat;
        let build_headers = |k: &str| {
            let mut h = upstream_headers(&request, backend, k, &attribution);
            if as_model.is_some() {
                h.retain(|(n, _)| !n.to_ascii_lowercase().starts_with("anthropic-"));
            }
            h
        };
        let headers = build_headers(&key);
        // From the first control-plane backend tried, the call's event
        // names the id it was sent under, whatever comes back.
        if let (Some(plane), None) = (backend.control_plane, &call.control_plane) {
            call.control_plane = Some(Verdict::default().record(plane, &attribution));
        }
        let mut sent =
            gateway
                .transport
                .send(&target, &request.method, &send_path, &headers, &send_body);
        if matches!(&sent, Ok(resp) if resp.status == 401)
            && matches!(backend.key, Some(super::KeySource::Command(_)))
        {
            gateway.invalidate_backend_key(&backend.name);
            if let Ok(fresh) = gateway.read_backend_key(backend) {
                if backend.control_plane.is_none() {
                    if let Some(plane) = gateway.token_held_by(&fresh) {
                        call.failed_over.push(format!(
                            "{}{HOLDS_A_TOKEN}{plane}, which is sent only to that backend",
                            backend.name
                        ));
                        continue;
                    }
                }
                if backend.control_plane.is_none() || fresh.chars().count() >= MIN_CONTROL_PLANE_KEY
                {
                    let retry_headers = build_headers(&fresh);
                    key = fresh;
                    sent = gateway.transport.send(
                        &target,
                        &request.method,
                        &send_path,
                        &retry_headers,
                        &send_body,
                    );
                }
            }
        }
        let verdict = match &sent {
            Ok(response) => Verdict::of(backend, &response.headers),
            Err(_) => Verdict::default(),
        };
        match sent {
            Err(Failure::Connect(why)) => {
                call.failed_over
                    .push(format!("{}: could not connect ({why})", backend.name));
            }
            Err(Failure::Exchange(why)) => {
                let why = format!("{}: {why}", backend.name);
                done(&mut call, "failed", 502, Some(why.clone()));
                refuse(
                    &mut out,
                    api,
                    502,
                    "failed",
                    &format!("Branchyard's model gateway: {why}"),
                    &[],
                );
                return;
            }
            // A redirect carrying the control plane's code is its decision:
            // final, though it is not relayed (below).
            Ok(response)
                if backend.control_plane.is_some()
                    && redirect(response.status)
                    && verdict.decided =>
            {
                answered = Some((response, backend, as_model, recording, verdict, key));
                break;
            }
            // A control plane's redirect is neither followed (it would carry
            // the credential elsewhere) nor relayed: that backend failed.
            Ok(response) if backend.control_plane.is_some() && redirect(response.status) => {
                call.failed_over.push(format!(
                    "{}: the control plane answered with a redirect ({}), not followed",
                    backend.name, response.status
                ));
            }
            // A control plane's own refusal is its decision, whatever the
            // status: no other backend is tried.
            Ok(response) if verdict.decided => {
                answered = Some((response, backend, as_model, recording, verdict, key));
                break;
            }
            Ok(mut response) if response.status >= 500 || response.status == 429 => {
                call.failed_over.push(match &verdict.request_id {
                    Some(id) => format!(
                        "{}: {} ({} request {id})",
                        backend.name,
                        response.status,
                        ControlPlane::Aiplex
                    ),
                    None => format!("{}: {}", backend.name, response.status),
                });
                // A control plane's answer is read whole and checked, within
                // a time bound; a plain backend's as it always was.
                let (kept, withheld) = match backend.control_plane {
                    Some(_) => match encoded(&response.headers) {
                        Some(coding) => (Vec::new(), Some(encoded_why(&coding))),
                        None => read_checked(&mut response, &key, gateway.transport.quiet()),
                    },
                    None => {
                        let mut kept = Vec::new();
                        best_effort(
                            "read the backend's error body",
                            (&mut response.body)
                                .take(MAX_ERROR_BODY as u64)
                                .read_to_end(&mut kept),
                        );
                        (kept, None)
                    }
                };
                last = Some((response, kept, backend, as_model, verdict, withheld, key));
            }
            Ok(response) => {
                answered = Some((response, backend, as_model, recording, verdict, key));
                break;
            }
        }
    }
    let Some((mut response, chosen, as_model, recording, verdict, key)) = answered else {
        match last {
            // Every backend failed: the harness gets the last one's
            // answer, as it would have from the provider, in its own API.
            Some((mut response, kept, backend, as_model, verdict, mut withheld, sent_key)) => {
                call.failed_over.pop();
                call.backend = Some(backend.name.clone());
                call.translated = as_model.clone();
                if let Some(plane) = backend.control_plane {
                    call.control_plane = Some(verdict.record(plane, &attribution));
                    let host = Target::parse(&backend.url)
                        .map(|t| t.host)
                        .unwrap_or_default();
                    if let Err(why) = hide_control_plane(&mut response.headers, &sent_key, &host) {
                        withheld = withheld.or(Some(why));
                    }
                }
                if withheld.is_none() {
                    call.retry_after = parse_retry_after_seconds(&response.headers);
                }
                let status = response.status;
                if let Some(why) = withheld {
                    // Neither shown nor kept: the harness gets Branchyard's
                    // own error, with the status.
                    let reason = with_note(
                        (!call.failed_over.is_empty()).then(|| call.failed_over.join("; ")),
                        Some(why.clone()),
                    );
                    done(&mut call, "failed", status, reason);
                    refuse(
                        &mut out,
                        api,
                        status,
                        "failed",
                        &format!("Branchyard's model gateway: {why}"),
                        &retry_after(&response.headers),
                    );
                    return;
                }
                // What the backend sent, before it is put in the harness's
                // API.
                let sse = is_sse(&response);
                let mut collector = Collector::new(sse);
                collector.feed(&kept);
                call.interception = Some(Box::new(Interception::new(asked, collector.finish())));
                let note = match gateway.audit {
                    Audit::Contents => {
                        keep_contents(state, &mut call, &request.body, &kept, sse, false)
                    }
                    Audit::Digests => None,
                };
                let why = (!call.failed_over.is_empty()).then(|| call.failed_over.join("; "));
                done(&mut call, "failed", status, with_note(why, note));
                let kept = match as_model {
                    Some(_) => translate::error_to_anthropic(status, &kept)
                        .to_string()
                        .into_bytes(),
                    None => kept,
                };
                best_effort(
                    "send the failed response head",
                    write_head(&mut out, &response, false),
                );
                best_effort(
                    "send the failed response body",
                    wire::write_chunk(&mut out, &kept),
                );
                best_effort("end the failed response", out.write_all(wire::LAST_CHUNK));
                best_effort("flush the failed response", out.flush());
            }
            None => {
                let why = call.failed_over.join("; ");
                let told: Vec<String> = call
                    .failed_over
                    .iter()
                    .map(|tried| match tried.split_once(HOLDS_A_TOKEN) {
                        Some((backend, _)) => {
                            format!("{backend}: its key is not one it may be sent")
                        }
                        None => tried.clone(),
                    })
                    .collect();
                done(&mut call, "failed", 502, Some(why));
                refuse(
                    &mut out,
                    api,
                    502,
                    "failed",
                    &format!(
                        "Branchyard's model gateway: no backend answered: {}",
                        told.join("; ")
                    ),
                    &[],
                );
            }
        }
        return;
    };
    let backend = chosen.name.clone();
    call.backend = Some(backend.clone());
    call.translated = as_model.clone();
    call.status = response.status;
    let no_body = request.method == "HEAD" || matches!(response.status, 204 | 304);
    let mut prefetched: Option<std::io::Cursor<Vec<u8>>> = None;
    let mut withheld: Option<String> = None;
    if let Some(plane) = chosen.control_plane {
        call.control_plane = Some(verdict.record(plane, &attribution));
        if redirect(response.status) {
            withheld = Some(format!(
                "the control plane refused with a redirect ({}), which is not relayed",
                response.status
            ));
        }
        if let Some(coding) = encoded(&response.headers) {
            withheld = Some(encoded_why(&coding));
        }
        let host = Target::parse(&chosen.url)
            .map(|t| t.host)
            .unwrap_or_default();
        if let Err(why) = hide_control_plane(&mut response.headers, &key, &host) {
            withheld = withheld.or(Some(why));
        }
        if withheld.is_none() && !response_ok(response.status) && !no_body {
            let (whole, why) = read_checked(&mut response, &key, gateway.transport.quiet());
            withheld = why;
            prefetched = Some(std::io::Cursor::new(whole));
        }
        if withheld.is_some() && response_ok(response.status) {
            call.status = 502;
        }
    }
    if withheld.is_none() && !response_ok(response.status) {
        call.retry_after = parse_retry_after_seconds(&response.headers);
    }
    let sse = is_sse(&response);
    call.streamed = sse;
    let backend_api = chosen.api;
    let keep = matches!(gateway.audit, Audit::Contents) && withheld.is_none();
    let mut reading = Reading::new(backend_api, sse, keep).recording(
        recording.then(|| gemini::Recorder::new(&gateway.signatures, &state.subject, sse)),
    );
    let mut buf = vec![0u8; 16 * 1024];
    let mut broken: Option<String> = None;
    let mut client_gone = false;
    let status = call.status;
    let source: &mut dyn Read = match prefetched.as_mut() {
        Some(bytes) => bytes,
        None => &mut response.body,
    };
    match (&as_model, sse && response_ok(status), &withheld) {
        (_, _, Some(why)) => {
            let label = match verdict.decided {
                true => "refused",
                false => "failed",
            };
            refuse(
                &mut out,
                api,
                status,
                label,
                &format!("Branchyard's model gateway: {why}"),
                &retry_after(&response.headers),
            );
        }
        (None, _, None) => {
            client_gone = write_head_parts(
                &mut out,
                status,
                &response.reason,
                &response.headers,
                no_body,
            )
            .is_err();
            if !no_body {
                loop {
                    match source.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            reading.feed(&buf[..n]);
                            if !client_gone && wire::write_chunk(&mut out, &buf[..n]).is_err() {
                                client_gone = true;
                                break;
                            }
                        }
                        Err(e) => {
                            broken = Some(broke_off(&e, gateway.transport.quiet()));
                            break;
                        }
                    }
                }
            }
        }
        (Some(_), true, None) => {
            client_gone =
                write_head_parts(&mut out, status, &response.reason, &response.headers, false)
                    .is_err();
            let mut translator = translate::StreamTranslator::new(&call.model);
            loop {
                match source.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        reading.feed(&buf[..n]);
                        let events = translator.feed(&buf[..n]);
                        if !client_gone
                            && !events.is_empty()
                            && wire::write_chunk(&mut out, &events).is_err()
                        {
                            client_gone = true;
                            break;
                        }
                    }
                    Err(e) => {
                        broken = Some(broke_off(&e, gateway.transport.quiet()));
                        break;
                    }
                }
            }
            let tail = translator.finish();
            if !client_gone
                && broken.is_none()
                && !tail.is_empty()
                && wire::write_chunk(&mut out, &tail).is_err()
            {
                client_gone = true;
            }
        }
        (Some(_), false, None) => {
            let mut whole = Vec::new();
            match source.take(MAX_BODY as u64 + 1).read_to_end(&mut whole) {
                Err(e) => broken = Some(broke_off(&e, gateway.transport.quiet())),
                Ok(_) if whole.len() > MAX_BODY => {
                    broken = Some("the backend's response is too large to translate".into())
                }
                Ok(_) => {}
            }
            reading.feed(&whole);
            let translated = match (&broken, response_ok(status)) {
                (Some(_), _) => None,
                (None, false) => Some(translate::error_to_anthropic(status, &whole).to_string()),
                (None, true) => match serde_json::from_slice::<Value>(&whole)
                    .map_err(|e| e.to_string())
                    .and_then(|v| translate::response_to_message(&v, &call.model))
                {
                    Ok(message) => Some(message.to_string()),
                    Err(why) => {
                        broken = Some(format!(
                            "the backend's answer could not be translated: {why}"
                        ));
                        None
                    }
                },
            };
            match translated {
                Some(text) => {
                    let mut headers: Vec<(String, String)> = response
                        .headers
                        .iter()
                        .filter(|(n, _)| !n.eq_ignore_ascii_case("content-type"))
                        .cloned()
                        .collect();
                    headers.push(("Content-Type".into(), "application/json".into()));
                    client_gone =
                        write_head_parts(&mut out, status, &response.reason, &headers, false)
                            .is_err()
                            || wire::write_chunk(&mut out, text.as_bytes()).is_err();
                }
                None => {
                    call.status = 502;
                    refuse(
                        &mut out,
                        api,
                        502,
                        "failed",
                        &format!(
                            "Branchyard's model gateway: {}",
                            broken
                                .as_deref()
                                .unwrap_or("the backend's answer could not be read")
                        ),
                        &[],
                    );
                }
            }
        }
    }
    let read = reading.finish();
    let (tokens, answered_model, meter_state) = (read.tokens, read.model, read.usage_state);
    if call.model.is_empty() {
        call.model = answered_model.unwrap_or_default();
    }
    let expects_usage = response_ok(call.status) && !listing && !model_less_rpc;
    let usage_state = if expects_usage {
        match tokens {
            None => UsageState::Absent,
            Some(_) if client_gone || broken.is_some() => UsageState::Partial,
            Some(_) => meter_state,
        }
    } else {
        tokens.map_or(UsageState::Reported, |_| meter_state)
    };
    call.tokens = tokens;
    call.usage_state = usage_state;
    call.interception = Some(Box::new(Interception::new(asked, read.observed)));
    let note = match &read.kept {
        Some(kept) => keep_contents(state, &mut call, &request.body, kept, sse, read.truncated),
        None => None,
    };
    let priced = as_model.clone().unwrap_or_else(|| call.model.clone());
    call.cost_usd = tokens.and_then(|t| gateway.cost(backend_api, &priced, &t));
    let reason = match (client_gone, broken.clone()) {
        (_, Some(why)) => Some(why),
        (true, None) => Some("the harness closed the connection".to_owned()),
        _ if response_ok(call.status) && tokens.is_none() && !call.model.is_empty() => {
            Some("the response carried no usage".to_owned())
        }
        _ => None,
    };
    let reason = with_note(with_note(reason, note), withheld.clone());
    let status = call.status;
    let (decision, reason) = match (response_ok(status), verdict.decided) {
        (true, _) => ("allowed", reason),
        (false, true) => ("refused", with_note(Some(verdict.reason(chosen)), reason)),
        (false, false) => ("failed", reason),
    };
    // Never write estimated tokens into the stored token columns: absent usage
    // stays 0 with `usage_state = absent`, and token budgets charge worst case
    // (`requested_max_tokens` or `unknown_usage_tokens`) separately.
    let stored_tokens = tokens.unwrap_or_default();
    let requested_max_tokens = extract_request_max_tokens(json.as_ref());
    let requested_model =
        (!call.model.is_empty() && call.model != priced).then(|| call.model.clone());
    let row = UsageRecord {
        id: attribution.client_request_id.clone(),
        at_ms: now_ms(),
        branch: state.by_branch.clone(),
        dag: state.by_dag.clone(),
        turn: state.turn,
        subject: state.subject.clone(),
        model: priced,
        requested_model,
        api: backend_api,
        backend: backend.clone(),
        tokens: stored_tokens,
        usage_state,
        requested_max_tokens,
        cost_usd: call.cost_usd,
        latency_ms: started.elapsed().as_millis() as u64,
        status,
        streamed: call.streamed,
    };
    if let Some(cost) = call.cost_usd {
        *state.metered.lock_recovering("metered") += cost;
    }
    if let Err(err) = state.yard.store().usage().put_usage(&row) {
        let gaps = state.usage_gaps.fetch_add(1, Ordering::SeqCst) + 1;
        best_effort("record the model usage", Err::<(), _>(&err));
        let warning = RecordedEvent {
            at_ms: now_ms(),
            activity: Activity::Warning(format!(
                "model usage row {} could not be stored ({err}); turn usage_gaps is now {gaps}",
                row.id
            )),
        };
        best_effort(
            "record the usage gap warning",
            state.yard.store().append(&state.branch, &warning, None),
        );
    }
    done(&mut call, decision, status, reason);
    write_window_telemetry(
        state,
        index,
        &call,
        &request.headers,
        &verdict,
        &attribution,
    );
    alert(state);
    if !no_body && !client_gone && broken.is_none() && withheld.is_none() {
        best_effort("end the streamed response", out.write_all(wire::LAST_CHUNK));
    }
    best_effort("flush the streamed response", out.flush());
}

/// Atomically publish context-window telemetry to `state.window_file`
/// (`CTX_WINDOW_FILE`) when a forwarded call carries positive input tokens.
fn write_window_telemetry(
    state: &TurnState,
    route_index: Option<usize>,
    call: &ModelCall,
    request_headers: &[(String, String)],
    verdict: &Verdict,
    attribution: &Attribution,
) {
    let Some(path) = &state.window_file else {
        return;
    };
    let Some(tokens) = call.tokens else {
        return;
    };
    let context_tokens = tokens.input_total();
    if context_tokens == 0 {
        return;
    };
    let beta_1m = request_headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("anthropic-beta") && value.contains("context-1m")
    });
    let limit = route_index
        .and_then(|i| state.gateway.routes.get(i))
        .and_then(|r| r.context_window)
        .unwrap_or_else(|| super::pricing::context_window(&call.model, beta_1m))
        .max(1);
    let window_pct = ((1000.0 * context_tokens as f64) / (limit as f64)).round() / 10.0;
    let request_id = verdict
        .request_id
        .as_deref()
        .unwrap_or(attribution.client_request_id.as_str());
    let doc = json!({
        "window_pct": window_pct,
        "context_tokens": context_tokens,
        "last_input_tokens": context_tokens,
        "context_limit": limit,
        "input_tokens": tokens.input,
        "cache_read_tokens": tokens.cache_read,
        "output_tokens": tokens.output,
        "model": call.model,
        "api": call.api.as_str(),
        "request_id": request_id,
    });
    best_effort(
        "write context window telemetry",
        crate::context_sidecar::write_window_file(path, &doc),
    );
}

/// The chat completion `body` as a Gemini backend takes it (`gemini`): the
/// fields its endpoint rejects stripped, and replayed tool calls given their
/// thought signatures, as the turn's person's calls recorded them. A body
/// that is not JSON goes as it is.
fn for_gemini_backend(state: &TurnState, backend: &Backend, model: &str, body: Vec<u8>) -> Vec<u8> {
    let Ok(mut request) = serde_json::from_slice::<Value>(&body) else {
        return body;
    };
    let prepared = gemini::prepare(&mut request, &state.gateway.signatures, &state.subject);
    gemini::log(&backend.name, model, &prepared);
    match prepared.changed() {
        true => serde_json::to_vec(&request).unwrap_or(body),
        false => body,
    }
}

/// The longest value of a header the gateway relays between the harness and
/// a control-plane backend, in bytes; a longer one is dropped.
pub(crate) const MAX_RELAYED_VALUE: usize = 256;

/// The shortest key a control-plane backend may be called with: a token,
/// long enough that finding it in an answer means the answer holds it.
pub(crate) const MIN_CONTROL_PLANE_KEY: usize = 16;

/// How long a control-plane backend's answer that is not a success may take
/// to arrive whole, so it can be checked before the harness sees it.
pub(crate) const ERROR_BODY_TIME: Duration = Duration::from_secs(30);

/// The content coding an answer or a request says its body is in, when it
/// is not `identity`.
fn encoded(headers: &[(String, String)]) -> Option<String> {
    headers
        .iter()
        .filter(|(n, _)| n.eq_ignore_ascii_case("content-encoding"))
        .map(|(_, v)| v.trim().to_ascii_lowercase())
        .find(|v| !v.is_empty() && v != "identity")
        .map(|coding| {
            let shown =
                coding.len() <= 32 && coding.bytes().all(|b| b.is_ascii_graphic() || b == b' ');
            match shown {
                true => coding,
                false => "a coding too long or not printable to show".to_owned(),
            }
        })
}

/// Parse `Retry-After` (integer/fractional seconds or HTTP-date) or
/// `Retry-After-Ms` into non-negative seconds (`0.0..=86_400.0`) for
/// [`ModelCall::retry_after`].
fn parse_retry_after_seconds(headers: &[(String, String)]) -> Option<f64> {
    const MAX_RETRY_AFTER_SECS: f64 = 86_400.0;
    let accept = |secs: f64| -> Option<f64> {
        (secs.is_finite() && (0.0..=MAX_RETRY_AFTER_SECS).contains(&secs)).then_some(secs + 0.0)
    };
    if let Some((_, raw)) = headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case("retry-after"))
    {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            if let Ok(secs) = trimmed.parse::<f64>() {
                if let Some(s) = accept(secs) {
                    return Some(s);
                }
            }
            if let Ok(at) = branchyard_support::time::parse_http_date(trimmed) {
                let now = now_ms();
                if at > now {
                    if let Some(s) = accept(((at - now) as f64) / 1000.0) {
                        return Some(s);
                    }
                }
            }
        }
    }
    if let Some((_, raw)) = headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case("retry-after-ms"))
    {
        if let Ok(ms) = raw.trim().parse::<f64>() {
            if ms.is_finite() && ms >= 0.0 {
                if let Some(s) = accept(ms / 1000.0) {
                    return Some(s);
                }
            }
        }
    }
    None
}

/// Whether `value` is a delay in seconds (at most a day, integer or simple
/// decimal) or a future HTTP date.
fn retry_after_ok(value: &str) -> bool {
    if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        return value.len() <= 6 && value.parse::<u32>().is_ok_and(|s| s <= 86_400);
    }
    if let Some((whole, frac)) = value.split_once('.') {
        if !whole.is_empty()
            && whole.len() <= 6
            && !frac.is_empty()
            && frac.len() <= 6
            && whole.bytes().all(|b| b.is_ascii_digit())
            && frac.bytes().all(|b| b.is_ascii_digit())
        {
            return value.parse::<f64>().is_ok_and(|s| s <= 86_400.0);
        }
    }
    branchyard_support::time::parse_http_date(value).is_ok_and(|at| at > now_ms())
}

/// Whether `value` is a `type/subtype` media type, with parameters.
fn media_type_ok(value: &str) -> bool {
    let token = |t: &str| {
        !t.is_empty()
            && t.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$&^_.+-".contains(&b))
    };
    let essence = value.split(';').next().unwrap_or("").trim();
    matches!(essence.split_once('/'), Some((kind, sub)) if token(kind) && token(sub))
}

/// Whether a control-plane backend's response header `name: value` may
/// reach the harness: its name on the allow-list, neither name nor value
/// holding `key`, the value short, printable, naming no URL and not the
/// backend's `host`, and of its header's grammar where that is known.
fn relayable(name: &str, value: &str, key: &str, host: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let held = |text: &str| !key.is_empty() && text.contains(key);
    from_control_plane(name)
        && !held(name)
        && !held(value)
        && value.len() <= MAX_RELAYED_VALUE
        && value.bytes().all(|b| (0x20..0x7f).contains(&b))
        && !value.contains("://")
        && (host.is_empty()
            || !value
                .to_ascii_lowercase()
                .contains(&host.to_ascii_lowercase()))
        && match lower.as_str() {
            "retry-after" => retry_after_ok(value.trim()),
            "retry-after-ms" => {
                let ms = value.trim();
                !ms.is_empty()
                    && ms.len() <= 8
                    && ms.bytes().all(|b| b.is_ascii_digit())
                    && ms.parse::<u32>().is_ok_and(|ms| ms <= 86_400_000)
            }
            "request-id" | "x-request-id" => {
                request_id_ok(value)
                    && value.parse::<std::net::IpAddr>().is_err()
                    && value.parse::<std::net::SocketAddr>().is_err()
            }
            "x-should-retry" => matches!(value.trim(), "true" | "false"),
            "content-type" => media_type_ok(value),
            _ => true,
        }
}

/// Keep of a control-plane backend's answer only the headers a harness's
/// SDK reads ([`CONTROL_PLANE_RESPONSE_HEADERS`]) whose values pass
/// [`relayable`], one of each name: a name the answer sends twice is
/// dropped. `Err` when the content type was dropped, which leaves the
/// answer unusable: then it is a failure of that backend.
fn hide_control_plane(
    headers: &mut Vec<(String, String)>,
    key: &str,
    host: &str,
) -> Result<(), String> {
    let typed = headers
        .iter()
        .any(|(n, _)| n.eq_ignore_ascii_case("content-type"));
    let count = |name: &str| {
        headers
            .iter()
            .filter(|(n, _)| n.eq_ignore_ascii_case(name))
            .count()
    };
    let once: Vec<bool> = headers.iter().map(|(n, _)| count(n) == 1).collect();
    let mut kept = once.into_iter();
    headers.retain(|(n, v)| kept.next().unwrap_or(false) && relayable(n, v, key, host));
    let still = headers
        .iter()
        .any(|(n, _)| n.eq_ignore_ascii_case("content-type"));
    match typed && !still {
        true => Err("the control plane's answer was withheld: its Content-Type \
                     could not be relayed"
            .to_owned()),
        false => Ok(()),
    }
}

/// Read a control-plane backend's answer that is not a success, whole: at
/// most one byte past [`MAX_ERROR_BODY`] and within [`ERROR_BODY_TIME`]
/// in all.
fn read_checked(
    response: &mut upstream::Response,
    key: &str,
    quiet: Duration,
) -> (Vec<u8>, Option<String>) {
    let deadline = Instant::now() + ERROR_BODY_TIME;
    let mut whole = Vec::new();
    let mut buf = vec![0u8; 16 * 1024];
    let late = || {
        format!(
            "the control plane's answer was withheld: it could not be read in time \
             (within {})",
            branchyard_support::time::human_duration(ERROR_BODY_TIME)
        )
    };
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return (whole, Some(late()));
        }
        if let Err(e) = response.wait_at_most(left.min(quiet)) {
            return (
                whole,
                Some(format!(
                    "the control plane's answer was withheld: its read could not be bounded: {e}"
                )),
            );
        }
        match response.body.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                whole.extend_from_slice(&buf[..n]);
                if whole.len() > MAX_ERROR_BODY {
                    break;
                }
            }
            Err(e) if quiet_read(&e) && Instant::now() >= deadline => return (whole, Some(late())),
            Err(e) => {
                return (
                    whole,
                    Some(format!(
                        "the control plane's answer was withheld: {}",
                        broke_off(&e, quiet)
                    )),
                )
            }
        }
    }
    let why = withhold(&whole, key, whole.len() > MAX_ERROR_BODY).map(str::to_owned);
    (whole, why)
}

/// Why an answer in a content coding the gateway did not ask for is withheld.
fn encoded_why(coding: &str) -> String {
    format!(
        "the control plane's answer was withheld: it was encoded ({coding}), which the gateway \
         did not ask for, so it could not be checked"
    )
}

/// Whether a read failed because it waited out its timeout.
fn quiet_read(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

/// What went wrong reading a backend's answer, saying so when it went
/// quiet for `quiet`.
fn broke_off(e: &io::Error, quiet: Duration) -> String {
    match quiet_read(e) {
        true => format!(
            "the backend's response timed out: nothing for {}",
            branchyard_support::time::human_duration(quiet)
        ),
        false => format!("the backend's response broke off: {e}"),
    }
}

/// The `Retry-After` of an answer, for an error the gateway writes itself.
fn retry_after(headers: &[(String, String)]) -> Vec<(&'static str, String)> {
    headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case("retry-after"))
        .map(|(_, v)| ("Retry-After", v.clone()))
        .into_iter()
        .collect()
}

/// Whether `status` is a redirect, which the gateway neither follows nor
/// relays from a control-plane backend.
fn redirect(status: u16) -> bool {
    (300..400).contains(&status) && status != 304
}

/// Why a control-plane backend's answer that is not a success is withheld
/// from the harness, if it is.
fn withhold(body: &[u8], key: &str, cut: bool) -> Option<&'static str> {
    let key = key.as_bytes();
    if !key.is_empty() && body.windows(key.len()).any(|w| w == key) {
        return Some(
            "the control plane's answer was withheld: it held the credential the gateway sent",
        );
    }
    cut.then_some(
        "the control plane's answer was withheld: it was too large to check for the credential",
    )
}

fn response_ok(status: u16) -> bool {
    (200..400).contains(&status)
}

fn is_sse(response: &upstream::Response) -> bool {
    response
        .header("content-type")
        .is_some_and(|t| t.to_ascii_lowercase().starts_with("text/event-stream"))
}

struct Reading<'a> {
    meter: Meter,
    collector: Collector,
    kept: Option<Vec<u8>>,
    truncated: bool,
    recorder: Option<gemini::Recorder<'a>>,
}

/// Extract the request's declared output token ceiling when present and > 0:
/// Anthropic `max_tokens`, OpenAI chat `max_completion_tokens` / `max_tokens`,
/// OpenAI responses `max_output_tokens`, or Gemini `generationConfig.maxOutputTokens`.
fn extract_request_max_tokens(json: Option<&Value>) -> Option<u64> {
    let value = json?;
    let direct = value
        .get("max_tokens")
        .or_else(|| value.get("max_completion_tokens"))
        .or_else(|| value.get("max_output_tokens"))
        .and_then(Value::as_u64);
    let gemini = value
        .get("generationConfig")
        .or_else(|| value.get("generation_config"))
        .and_then(|cfg| {
            cfg.get("maxOutputTokens")
                .or_else(|| cfg.get("max_output_tokens"))
        })
        .and_then(Value::as_u64);
    direct.or(gemini).filter(|&n| n > 0)
}

struct Finished {
    tokens: Option<Tokens>,
    model: Option<String>,
    usage_state: UsageState,
    observed: Observed,
    kept: Option<Vec<u8>>,
    truncated: bool,
}

impl<'a> Reading<'a> {
    fn new(api: Api, sse: bool, keep: bool) -> Reading<'a> {
        Reading {
            meter: Meter::new(api, sse),
            collector: Collector::new(sse),
            kept: keep.then(Vec::new),
            truncated: false,
            recorder: None,
        }
    }

    fn recording(mut self, recorder: Option<gemini::Recorder<'a>>) -> Reading<'a> {
        self.recorder = recorder;
        self
    }

    fn feed(&mut self, bytes: &[u8]) {
        self.meter.feed(bytes);
        self.collector.feed(bytes);
        if let Some(recorder) = self.recorder.as_mut() {
            recorder.feed(bytes);
        }
        if let Some(kept) = self.kept.as_mut() {
            if self.truncated || kept.len() + bytes.len() > audit::MAX_RESPONSE {
                self.truncated = true;
            } else {
                kept.extend_from_slice(bytes);
            }
        }
    }

    fn finish(self) -> Finished {
        if let Some(recorder) = self.recorder {
            recorder.finish();
        }
        let (tokens, model, usage_state) = self.meter.finish_with_state();
        Finished {
            tokens,
            model,
            usage_state,
            observed: self.collector.finish(),
            kept: self.kept,
            truncated: self.truncated,
        }
    }
}

fn keep_contents(
    state: &TurnState,
    call: &mut ModelCall,
    request: &[u8],
    response: &[u8],
    sse: bool,
    truncated: bool,
) -> Option<String> {
    let path = state.yard.store().model_audit(&state.branch, state.turn);
    let line = audit::Entry {
        at_ms: now_ms(),
        model: &call.model,
        backend: call.backend.as_deref().unwrap_or(""),
        request,
        response,
        sse,
        truncated,
    }
    .line();
    match audit::append(&path, &line) {
        Ok(()) => {
            let shown = path.strip_prefix(state.yard.root()).unwrap_or(&path);
            call.audit_file = Some(shown.to_string_lossy().into_owned());
            None
        }
        Err(e) => Some(format!(
            "the call's contents were not written to {}: {e}",
            path.display()
        )),
    }
}

fn with_note(reason: Option<String>, note: Option<String>) -> Option<String> {
    match (reason, note) {
        (Some(reason), Some(note)) => Some(format!("{reason}; {note}")),
        (reason, note) => reason.or(note),
    }
}

fn write_head(out: &mut TcpStream, response: &upstream::Response, no_body: bool) -> io::Result<()> {
    write_head_parts(
        out,
        response.status,
        &response.reason,
        &response.headers,
        no_body,
    )
}

fn write_head_parts(
    out: &mut TcpStream,
    status: u16,
    reason: &str,
    headers: &[(String, String)],
    no_body: bool,
) -> io::Result<()> {
    let mut head = format!("HTTP/1.1 {status} {reason}\r\n");
    for (name, value) in headers {
        let lower = name.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "connection"
                | "keep-alive"
                | "transfer-encoding"
                | "content-length"
                | "te"
                | "trailer"
                | "upgrade"
        ) || lower.starts_with("proxy-")
        {
            continue;
        }
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    if !no_body {
        head.push_str("Transfer-Encoding: chunked\r\n");
    }
    head.push_str("Connection: close\r\n\r\n");
    out.write_all(head.as_bytes())?;
    out.flush()
}

/// Start timestamp (ms) of a configured [`super::BudgetWindowConfig`] at `now`.
pub(super) fn window_start_ms(w: &super::BudgetWindowConfig, now: u64) -> Result<u64, String> {
    match w.kind.as_str() {
        "rolling" => {
            let hours = w.hours.unwrap_or(1);
            Ok(now.saturating_sub(u64::from(hours).saturating_mul(3_600_000)))
        }
        "calendar" => {
            let window = branchyard_support::time::CalendarWindow {
                unit: w.unit.as_deref().unwrap_or("day"),
                reset_hour: w.reset_hour.unwrap_or(0),
                weekday: w.weekday.as_deref(),
                day_of_month: w.day_of_month,
                timezone: w.timezone.as_deref(),
            };
            branchyard_support::time::calendar_window_start_ms(now, &window)
                .map_err(|e| e.to_string())
        }
        other => Err(format!("unknown budget window kind {other:?}")),
    }
}

fn row_in_dag(state: &TurnState, row: &UsageRecord, dag: &str) -> bool {
    if let Some(row_dag) = &row.dag {
        return row_dag == dag;
    }
    if row.branch == dag || row.branch == state.by_branch {
        return true;
    }
    let local = match &state.gateway.branch_scope {
        Some(scope) => row
            .branch
            .strip_prefix(scope.as_str())
            .and_then(|r| r.strip_prefix('/'))
            .unwrap_or(&row.branch),
        None => row.branch.as_str(),
    };
    let store = state.yard.store();
    let Ok(record) = store.read(local) else {
        return false;
    };
    super::dag_root_branch(&store, &record)
        .map(|root| state.gateway.by_branch(&root))
        .as_deref()
        == Some(dag)
}

fn row_matches_window(state: &TurnState, w: &super::BudgetWindowConfig, row: &UsageRecord) -> bool {
    let partition_ok = match w.partition.as_deref().unwrap_or("shared") {
        "shared" => true,
        "per_actor" => row.subject.trim() == state.subject.trim(),
        "per_branch" => row.branch == state.by_branch,
        "per_dag" => match &state.by_dag {
            Some(dag) => row_in_dag(state, row, dag),
            None => row.branch == state.by_branch,
        },
        _ => true,
    };
    if !partition_ok {
        return false;
    }
    if !w.models.is_empty()
        && !w.models.iter().any(|pat| {
            super::any_spelling(pat, &row.model)
                || row
                    .requested_model
                    .as_deref()
                    .is_some_and(|req| super::any_spelling(pat, req))
        })
    {
        return false;
    }
    if !w.backends.is_empty() && !w.backends.iter().any(|b| b == &row.backend) {
        return false;
    }
    true
}

/// Refuse a call the branch's budget, the cost limits above it or the
/// yard's non-backend-narrowed period and window budgets leave no room for.
fn within_budgets(state: &TurnState, call_model: &str) -> Result<(), String> {
    let metered = *state.metered.lock_recovering("metered");
    let store = state.yard.store();
    if let Some(max) = state.max_usd {
        let held = store.read(&state.branch).map_or(state.held, |record| {
            crate::delegation::reserved(&store, &record)
        });
        let spent = state.cost_before + held + metered;
        if spent >= max {
            return Err(format!(
                "the branch's budget is spent (max_usd: ${spent:.4} of ${max:.2})"
            ));
        }
    }
    let own = state.cost_before + metered;
    if let Some(cap) = crate::delegation::capped_above(&store, &state.branch, Some(own)) {
        return Err(format!(
            "the cost limit above this branch is spent ({})",
            cap.spent_text()
        ));
    }
    let budget = &state.gateway.budget;
    let has_legacy = budget.daily_usd.is_some()
        || budget.monthly_usd.is_some()
        || budget.daily_tokens.is_some()
        || budget.monthly_tokens.is_some();
    if !has_legacy && budget.windows.is_empty() {
        return Ok(());
    }
    let now = now_ms();
    let (day_start, month_start) = branchyard_support::time::period_starts(now);
    let mut earliest = if has_legacy {
        month_start.min(day_start)
    } else {
        now
    };
    let mut window_starts = Vec::with_capacity(budget.windows.len());
    for w in &budget.windows {
        let start = window_start_ms(w, now)?;
        earliest = earliest.min(start);
        window_starts.push(start);
    }
    let rows = store
        .usage()
        .usage_since(earliest)
        .map_err(|e| format!("could not read the yard's model usage: {e}"))?;
    let unknown_charge = state.gateway.unknown_usage_tokens;
    if has_legacy {
        let mut day = super::UsageTotals::default();
        let mut month = super::UsageTotals::default();
        let mut day_budget_tokens = 0u64;
        let mut month_budget_tokens = 0u64;
        for row in &rows {
            if row.at_ms >= month_start {
                month.add(row);
                month_budget_tokens =
                    month_budget_tokens.saturating_add(row.budget_tokens(unknown_charge));
            }
            if row.at_ms >= day_start {
                day.add(row);
                day_budget_tokens =
                    day_budget_tokens.saturating_add(row.budget_tokens(unknown_charge));
            }
        }
        for (limit, used, what) in [
            (budget.daily_usd, day.cost_usd, "daily_usd"),
            (budget.monthly_usd, month.cost_usd, "monthly_usd"),
        ] {
            if let Some(limit) = limit {
                if used >= limit {
                    return Err(format!(
                        "the yard's {what} budget is spent (${used:.4} of ${limit:.2})"
                    ));
                }
            }
        }
        for (limit, used, what) in [
            (budget.daily_tokens, day_budget_tokens, "daily_tokens"),
            (budget.monthly_tokens, month_budget_tokens, "monthly_tokens"),
        ] {
            if let Some(limit) = limit {
                if used >= limit {
                    return Err(format!(
                        "the yard's {what} budget is spent ({used} of {limit} tokens)"
                    ));
                }
            }
        }
    }
    for (idx, (w, start)) in budget.windows.iter().zip(window_starts).enumerate() {
        if !w.backends.is_empty() {
            continue;
        }
        if !w.models.is_empty()
            && !call_model.trim().is_empty()
            && !w
                .models
                .iter()
                .any(|pat| super::any_spelling(pat, call_model))
        {
            continue;
        }
        let mut totals = super::UsageTotals::default();
        let mut budget_tokens = 0u64;
        for row in &rows {
            if row.at_ms >= start && row_matches_window(state, w, row) {
                totals.add(row);
                budget_tokens = budget_tokens.saturating_add(row.budget_tokens(unknown_charge));
            }
        }
        let label = w.label(idx);
        if let Some(limit) = w.limit_usd {
            if totals.cost_usd >= limit {
                return Err(format!(
                    "the yard's {label} budget window is spent (${:.4} of ${limit:.2})",
                    totals.cost_usd
                ));
            }
        }
        if let Some(limit) = w.limit_tokens {
            let used = budget_tokens;
            if used >= limit {
                return Err(format!(
                    "the yard's {label} budget window is spent ({used} of {limit} tokens)"
                ));
            }
        }
    }
    Ok(())
}

/// Filter `order` against backend-narrowed `[[models.budget.windows]]` (so an
/// exhausted primary backend cleanly fails over to remaining fallback backends)
/// and fail closed on USD-only windows when a matched model has no known price.
fn filter_backends_within_budgets<'a>(
    state: &TurnState,
    api: Api,
    call_model: &str,
    route_index: Option<usize>,
    non_generating: bool,
    order: Vec<&'a Backend>,
) -> Result<Vec<&'a Backend>, String> {
    let budget = &state.gateway.budget;
    if budget.windows.is_empty() || order.is_empty() {
        return Ok(order);
    }
    let unknown_charge = state.gateway.unknown_usage_tokens;
    let now = now_ms();
    let mut earliest = now;
    let mut window_starts = Vec::with_capacity(budget.windows.len());
    for w in &budget.windows {
        let start = window_start_ms(w, now)?;
        earliest = earliest.min(start);
        window_starts.push(start);
    }
    let route_backend_model = route_index
        .and_then(|i| state.gateway.routes.get(i))
        .and_then(|r| r.backend_model.as_deref());
    let need_rows = budget
        .windows
        .iter()
        .any(|w| !w.backends.is_empty() || (route_backend_model.is_some() && !w.models.is_empty()));
    let rows = if need_rows {
        state
            .yard
            .store()
            .usage()
            .usage_since(earliest)
            .map_err(|e| format!("could not read the yard's model usage: {e}"))?
    } else {
        Vec::new()
    };
    let mut cached_totals: Vec<Option<(super::UsageTotals, u64)>> =
        vec![None; budget.windows.len()];

    let mut kept = Vec::with_capacity(order.len());
    let mut first_err: Option<String> = None;
    for cand in order {
        let priced_model = if api.accepts_from(cand.api, cand.control_plane.is_some()) {
            call_model
        } else {
            route_backend_model.unwrap_or(call_model)
        };
        let mut rejected: Option<String> = None;
        for (idx, (w, start)) in budget
            .windows
            .iter()
            .zip(window_starts.iter().copied())
            .enumerate()
        {
            if !w.backends.is_empty() && !w.backends.iter().any(|wb| wb == &cand.name) {
                continue;
            }
            if !w.models.is_empty() {
                if call_model.trim().is_empty() && priced_model.trim().is_empty() {
                    continue;
                }
                let matches_model = w.models.iter().any(|pat| {
                    super::any_spelling(pat, call_model) || super::any_spelling(pat, priced_model)
                });
                if !matches_model {
                    continue;
                }
            }
            let label = w.label(idx);
            if !non_generating
                && !priced_model.trim().is_empty()
                && w.limit_usd.is_some()
                && w.limit_tokens.is_none()
                && state
                    .gateway
                    .cost(cand.api, priced_model.trim(), &Tokens::default())
                    .is_none()
            {
                rejected = Some(format!(
                    "the yard's {label} budget window limits USD spend, and {} has no known price \
                     (configure [models.prices] or limit_tokens)",
                    priced_model.trim()
                ));
                break;
            }
            if !w.backends.is_empty() || priced_model != call_model {
                let (totals, budget_tokens) = cached_totals[idx].get_or_insert_with(|| {
                    let mut t = super::UsageTotals::default();
                    let mut bt = 0u64;
                    for row in &rows {
                        if row.at_ms >= start && row_matches_window(state, w, row) {
                            t.add(row);
                            bt = bt.saturating_add(row.budget_tokens(unknown_charge));
                        }
                    }
                    (t, bt)
                });
                if let Some(limit) = w.limit_usd {
                    if totals.cost_usd >= limit {
                        rejected = Some(format!(
                            "the yard's {label} budget window is spent (${:.4} of ${limit:.2})",
                            totals.cost_usd
                        ));
                        break;
                    }
                }
                if let Some(limit) = w.limit_tokens {
                    let used = *budget_tokens;
                    if used >= limit {
                        rejected = Some(format!(
                            "the yard's {label} budget window is spent ({used} of {limit} tokens)"
                        ));
                        break;
                    }
                }
            }
        }
        match rejected {
            None => kept.push(cand),
            Some(err) => {
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }
    }
    if kept.is_empty() {
        return Err(first_err.unwrap_or_else(|| "the yard's budget window is spent".to_owned()));
    }
    Ok(kept)
}

/// Record an alert for each period or configured window whose spending
/// passed its alert threshold, once per window start in this process.
fn alert(state: &TurnState) {
    let budget = &state.gateway.budget;
    let unknown_charge = state.gateway.unknown_usage_tokens;
    let default_at = budget.alert_at.unwrap_or(0.8);
    let has_legacy = budget.daily_usd.is_some()
        || budget.monthly_usd.is_some()
        || budget.daily_tokens.is_some()
        || budget.monthly_tokens.is_some();
    if !has_legacy && budget.windows.is_empty() {
        return;
    }
    let now = now_ms();
    let (day_start, month_start) = branchyard_support::time::period_starts(now);
    let mut earliest = if has_legacy {
        month_start.min(day_start)
    } else {
        now
    };
    let mut window_starts = Vec::with_capacity(budget.windows.len());
    for w in &budget.windows {
        let Ok(start) = window_start_ms(w, now) else {
            return;
        };
        earliest = earliest.min(start);
        window_starts.push(start);
    }
    let Ok(rows) = state.yard.store().usage().usage_since(earliest) else {
        return;
    };
    if has_legacy {
        let mut day = super::UsageTotals::default();
        let mut month = super::UsageTotals::default();
        let mut day_budget_tokens = 0u64;
        let mut month_budget_tokens = 0u64;
        for row in &rows {
            if row.at_ms >= month_start {
                month.add(row);
                month_budget_tokens =
                    month_budget_tokens.saturating_add(row.budget_tokens(unknown_charge));
            }
            if row.at_ms >= day_start {
                day.add(row);
                day_budget_tokens =
                    day_budget_tokens.saturating_add(row.budget_tokens(unknown_charge));
            }
        }
        let checks = [
            ("day", "usd", day.cost_usd, budget.daily_usd, day_start),
            (
                "month",
                "usd",
                month.cost_usd,
                budget.monthly_usd,
                month_start,
            ),
            (
                "day",
                "tokens",
                day_budget_tokens as f64,
                budget.daily_tokens.map(|t| t as f64),
                day_start,
            ),
            (
                "month",
                "tokens",
                month_budget_tokens as f64,
                budget.monthly_tokens.map(|t| t as f64),
                month_start,
            ),
        ];
        for (period, unit, used, limit, start) in checks {
            let Some(limit) = limit else { continue };
            if state.gateway.should_alert(
                &format!("legacy:{period}:{unit}"),
                Some(start),
                used >= default_at * limit,
            ) {
                append(
                    state,
                    ModelActivity::Alert {
                        period: period.to_owned(),
                        unit: unit.to_owned(),
                        used,
                        limit,
                    },
                );
            }
        }
    }
    for (idx, (w, start)) in budget.windows.iter().zip(window_starts).enumerate() {
        let mut totals = super::UsageTotals::default();
        let mut budget_tokens = 0u64;
        for row in &rows {
            if row.at_ms >= start && row_matches_window(state, w, row) {
                totals.add(row);
                budget_tokens = budget_tokens.saturating_add(row.budget_tokens(unknown_charge));
            }
        }
        let scope = match w.partition.as_deref().unwrap_or("shared") {
            "per_actor" => format!("actor:{}", state.subject.trim()),
            "per_branch" => format!("branch:{}", state.by_branch),
            "per_dag" => match &state.by_dag {
                Some(dag) => format!("dag:{dag}"),
                None => format!("branch:{}", state.by_branch),
            },
            _ => "shared".to_owned(),
        };
        let calendar_start = match w.kind.as_str() {
            "rolling" => None,
            _ => Some(start),
        };
        let label = w.label(idx);
        let at = w.alert_at.unwrap_or(default_at);
        for (unit, used, limit) in [
            ("usd", totals.cost_usd, w.limit_usd),
            (
                "tokens",
                budget_tokens as f64,
                w.limit_tokens.map(|t| t as f64),
            ),
        ] {
            let Some(limit) = limit else { continue };
            let key = format!("win:{idx}:{scope}:{unit}");
            if state
                .gateway
                .should_alert(&key, calendar_start, used >= at * limit)
            {
                append(
                    state,
                    ModelActivity::Alert {
                        period: label.clone(),
                        unit: unit.to_owned(),
                        used,
                        limit,
                    },
                );
            }
        }
    }
}

fn record(state: &TurnState, call: &ModelCall) {
    append(state, ModelActivity::Call(Box::new(call.clone())));
}

fn append(state: &TurnState, activity: ModelActivity) {
    let event = RecordedEvent {
        at_ms: now_ms(),
        activity: Activity::Model(Box::new(activity)),
    };
    best_effort(
        "append the event to the branch's log",
        state.yard.store().append(&state.branch, &event, None),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_json_routes_body_is_read_as_its_backend_will_read_it_or_not_routed() {
        let request = |method: &str, body: &[u8], headers: &[(&str, &str)]| Request {
            method: method.to_owned(),
            target: String::new(),
            headers: headers
                .iter()
                .map(|(n, v)| ((*n).to_owned(), (*v).to_owned()))
                .collect(),
            body: body.to_vec(),
        };
        let why = |path: &str, body: &[u8], headers: &[(&str, &str)]| {
            let json: Option<Value> = serde_json::from_slice(body).ok();
            unread_body(&request("POST", body, headers), path, json.as_ref())
        };
        let said = |route: &str, what: &str| {
            Some(format!(
                "the body of POST {route} {what}; with a control plane configured the gateway \
                 routes such a request only when it read the model as the backend will"
            ))
        };
        let unreadable = "is not JSON the gateway can read (valid UTF-8, one JSON value, nested \
                          no deeper than its parser reads)";
        let deep = format!(
            "{{\"model\":\"m\",\"x\":{}1{}}}",
            "[".repeat(200),
            "]".repeat(200)
        );
        for route in JSON_ROUTES {
            // Read: with a model, without one, and with a query.
            assert_eq!(why(route, br#"{"model":"m","messages":[]}"#, &[]), None);
            assert_eq!(why(route, br#"{"messages":[]}"#, &[]), None);
            assert_eq!(
                why(&format!("{route}?beta=true"), br#"{"model":"m"}"#, &[]),
                None
            );
            assert_eq!(why(route, br#"{"mod\u0065l":"m"}"#, &[]), None);
            // What serde_json refuses and another parser accepts.
            for body in [
                b"{\"model\":\"m\",\"x\":\"hi \xff\"}".as_slice(),
                deep.as_bytes(),
                br#"{"model":"m","x":"\ud800"}"#,
                b"",
                b"model=m",
                br#"{"model":"m"} {"model":"n"}"#,
            ] {
                assert_eq!(why(route, body, &[]), said(route, unreadable));
            }
            for body in [br#"["m"]"#.as_slice(), br#""m""#, b"7", b"null"] {
                assert_eq!(why(route, body, &[]), said(route, "is not a JSON object"));
            }
            for body in [
                br#"{"model":["m"]}"#.as_slice(),
                br#"{"model":7}"#,
                br#"{"model":null}"#,
                br#"{"model":{"id":"m"}}"#,
            ] {
                assert_eq!(
                    why(route, body, &[]),
                    said(route, "names a model that is not a string")
                );
            }
            for body in [
                br#"{"model":"m","model":"n"}"#.as_slice(),
                br#"{"model":"m","x":1,"mod\u0065l":"n"}"#,
            ] {
                assert_eq!(
                    why(route, body, &[]),
                    said(route, "names its model more than once")
                );
            }
            for body in [
                br#"{"Model":"m"}"#.as_slice(),
                br#"{"model":"m","MODEL":"n"}"#,
                br#"{"mOdEl":"m","model":"n"}"#,
            ] {
                assert_eq!(
                    why(route, body, &[]),
                    said(
                        route,
                        "has a member named model in another letter case, which some parsers \
                         read as the model"
                    )
                );
            }
            assert_eq!(
                why(route, br#"{"model":"m"}"#, &[("Content-Encoding", "gzip")]),
                said(route, "is encoded (gzip)")
            );
        }
        // A nested member is the request's own, and other requests are not
        // this check's: another path, another method.
        assert_eq!(
            why(
                "/v1/messages",
                br#"{"model":"m","metadata":{"Model":"x","model":"y"}}"#,
                &[]
            ),
            None
        );
        assert_eq!(why("/v1/embeddings", b"\xff", &[]), None);
        assert_eq!(why("/v1/messages/", b"\xff", &[]), None);
        // But any JSON object the gateway parsed names its model one way,
        // on whatever path: it routes by what it read.
        assert_eq!(
            why("/v1/embeddings", br#"{"model":"m","input":"x"}"#, &[]),
            None
        );
        assert_eq!(why("/v1/embeddings", br#"["m"]"#, &[]), None);
        for (body, what) in [
            (
                br#"{"model":"m","model":"n"}"#.as_slice(),
                "names its model more than once",
            ),
            (
                br#"{"Model":"m"}"#,
                "has a member named model in another letter case, which some parsers read \
                 as the model",
            ),
            (br#"{"model":7}"#, "names a model that is not a string"),
        ] {
            assert_eq!(
                why("/v1/embeddings", body, &[]),
                Some(format!(
                    "the body of POST /v1/embeddings {what}; with a control plane configured \
                     the gateway routes such a request only when it read the model as the \
                     backend will"
                ))
            );
        }
        // A method or a path that is not short and printable is not shown.
        let odd = unread_body(
            &request("P\u{1b}ST", br#"{"Model":"m"}"#, &[]),
            "/v1/x",
            serde_json::from_slice(br#"{"Model":"m"}"#).ok().as_ref(),
        );
        assert!(odd
            .unwrap()
            .starts_with("the body of this request has a member"));
        // A coding is named only when short and printable.
        let long = "x".repeat(3000);
        assert_eq!(
            why(
                "/v1/messages",
                br#"{"model":"m"}"#,
                &[("Content-Encoding", &long)]
            ),
            said(
                "/v1/messages",
                "is encoded (a coding too long or not printable to show)"
            )
        );
        assert_eq!(
            encoded(&[("content-encoding".to_owned(), "GZip, br".to_owned())]).as_deref(),
            Some("gzip, br")
        );
        assert_eq!(
            encoded(&[("Content-Encoding".to_owned(), "gz\u{1b}ip".to_owned())]).as_deref(),
            Some("a coding too long or not printable to show")
        );
        assert_eq!(
            unread_body(&request("GET", b"\xff", &[]), "/v1/messages", None),
            None
        );
        assert_eq!(
            model_members(br#"{"model":1,"Model":2,"MODEL":3,"x":{"model":4}}"#),
            (1, 2)
        );
        assert_eq!(model_members(b"[]"), (0, 0));
    }

    #[test]
    fn only_the_listed_routes_are_served_beside_a_control_plane() {
        use Api::{Anthropic, Generic, Openai};
        for (api, method, path) in [
            (Anthropic, "POST", "/v1/messages"),
            (Anthropic, "POST", "/v1/messages?beta=true"),
            (Anthropic, "POST", "/v1/messages/count_tokens"),
            (Anthropic, "POST", "/v1/messages/count_tokens?beta=true"),
            (Anthropic, "GET", "/v1/models"),
            (Anthropic, "GET", "/v1/models?limit=1000&after_id=x"),
            (Openai, "POST", "/v1/chat/completions"),
            (Openai, "POST", "/v1/responses"),
            (Openai, "GET", "/v1/models"),
            // A query is not the path, whatever it holds.
            (Openai, "GET", "/v1/models?next=/mcp"),
        ] {
            assert!(listed_route(api, method, path), "{method} {path}");
        }
        for (api, method, path) in [
            // What an access point serves beside them.
            (Anthropic, "POST", "/mcp"),
            (Anthropic, "POST", "/mcp/github"),
            (Anthropic, "POST", "/model/anthropic.claude-opus/converse"),
            (
                Anthropic,
                "POST",
                "/v1beta/models/gemini-pro:generateContent",
            ),
            (Openai, "POST", "/v1/embeddings"),
            (Openai, "POST", "/v1/moderations"),
            (Openai, "POST", "/v1/images/generations"),
            (Openai, "POST", "/v1/audio/speech"),
            (Openai, "GET", "/v1/realtime"),
            (Openai, "GET", "/v1/responses/resp_1"),
            (Openai, "GET", "/v1/models/gpt-5"),
            (Openai, "GET", "/v1beta/models"),
            (Openai, "GET", "/skills"),
            (Openai, "GET", "/v0.1/servers"),
            // The other API's routes, and other methods.
            (Anthropic, "POST", "/v1/chat/completions"),
            (Anthropic, "POST", "/v1/responses"),
            (Openai, "POST", "/v1/messages"),
            (Openai, "POST", "/v1/messages/count_tokens"),
            (Anthropic, "GET", "/v1/messages"),
            (Anthropic, "POST", "/v1/models"),
            (Anthropic, "DELETE", "/v1/models"),
            (Anthropic, "post", "/v1/messages"),
            (Generic, "POST", "/v1/messages"),
            (Generic, "GET", "/v1/models"),
            // A route in another spelling: compared as written.
            (Anthropic, "POST", "/v1/messages/"),
            (Anthropic, "POST", "//v1/messages"),
            (Anthropic, "POST", "/v1//messages"),
            (Anthropic, "POST", "/V1/messages"),
            (Anthropic, "POST", "/v1/messages/../mcp"),
            (Anthropic, "POST", "/v1/messages/..%2fmcp"),
            (Anthropic, "POST", "/v1/messages%3Fx"),
            (Anthropic, "POST", "/v1/messages#x"),
            (Anthropic, "POST", "/v1/messages;x"),
            (Anthropic, "POST", "/./v1/messages"),
            (Anthropic, "POST", ""),
            (Anthropic, "POST", "/"),
            (Anthropic, "POST", "?/v1/messages"),
        ] {
            assert!(!listed_route(api, method, path), "{method} {path}");
        }
        // The refusal names what was asked, without its query, and the
        // routes of the API; never text a terminal would act on.
        assert_eq!(
            not_a_listed_route(Anthropic, "POST", "/mcp/github?token=x"),
            "POST /mcp/github is not a route the gateway serves while a control plane is \
             configured (POST /v1/messages, POST /v1/messages/count_tokens, GET /v1/models)"
        );
        assert_eq!(
            not_a_listed_route(Openai, "GET", "/v1/../skills"),
            "GET /v1/../skills is not a route the gateway serves while a control plane is \
             configured (POST /v1/chat/completions, POST /v1/responses, GET /v1/models)"
        );
        for (method, path) in [
            ("POST", "/a\u{1b}[2J"),
            ("POST", "/a b"),
            ("POST", "/caf\u{e9}"),
            ("POST", ""),
            ("", "/mcp"),
            ("P\rOST", "/mcp"),
            ("POST", &format!("/{}", "a".repeat(96))),
            ("METHODTHATISTOOLONG", "/mcp"),
        ] {
            assert!(
                not_a_listed_route(Anthropic, method, path)
                    .starts_with("this request is not a route"),
                "{method:?} {path:?}"
            );
        }
    }

    #[test]
    fn paths_name_their_api() {
        assert_eq!(
            route("/anthropic/v1/messages?beta=true"),
            Some((Api::Anthropic, "/v1/messages?beta=true".into(), None))
        );
        assert_eq!(
            route("/openai/v1/responses"),
            Some((Api::Openai, "/v1/responses".into(), None))
        );
        assert_eq!(
            route("/backends/local/v1/generate"),
            Some((Api::Generic, "/v1/generate".into(), Some("local".into())))
        );
        assert_eq!(route("/anthropicx/v1"), None);
        assert_eq!(route("/backends/"), None);
        assert_eq!(route("/v1/messages"), None);
    }

    #[test]
    fn only_an_openai_chat_stream_is_asked_for_its_usage() {
        let mut chat = json!({"model": "gpt-5", "stream": true});
        assert!(with_stream_usage(
            Api::Openai,
            "/v1/chat/completions",
            &mut chat
        ));
        assert_eq!(chat["stream_options"]["include_usage"], true);
        assert!(!with_stream_usage(
            Api::Openai,
            "/v1/chat/completions",
            &mut chat
        ));
        let mut asked = json!({"stream": true, "stream_options": {"include_usage": false}});
        assert!(!with_stream_usage(
            Api::Openai,
            "/v1/chat/completions",
            &mut asked
        ));
        let mut plain = json!({"stream": false});
        assert!(!with_stream_usage(
            Api::Openai,
            "/v1/chat/completions",
            &mut plain
        ));
        let mut responses = json!({"stream": true});
        assert!(!with_stream_usage(
            Api::Openai,
            "/v1/responses",
            &mut responses
        ));
        let mut anthropic = json!({"stream": true});
        assert!(!with_stream_usage(
            Api::Anthropic,
            "/v1/chat/completions",
            &mut anthropic
        ));
    }

    #[test]
    fn errors_take_the_providers_shape() {
        let a: Value = serde_json::from_str(&error_body(Api::Anthropic, 403, "no")).unwrap();
        assert_eq!(a["type"], "error");
        assert_eq!(a["error"]["type"], "permission_error");
        let o: Value = serde_json::from_str(&error_body(Api::Openai, 429, "slow")).unwrap();
        assert_eq!(o["error"]["type"], "rate_limit_error");
        assert_eq!(o["error"]["message"], "slow");
    }

    /// A harness's connection to `take_request`: it sends `bytes` and
    /// closes its write side; what the gateway read, and what it answered.
    fn exchange(bytes: &[u8]) -> (Option<Request>, String) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        client.write_all(bytes).unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        let mut out = server.try_clone().unwrap();
        let mut reader = BufReader::new(server);
        let request = take_request(&mut reader, &mut out);
        drop((reader, out));
        let mut answer = String::new();
        // The gateway may reset the connection after answering a malformed
        // request; what it sent before the reset is the answer under test.
        branchyard_support::best_effort(
            "read the gateway answer",
            client.read_to_string(&mut answer),
        );
        (request, answer)
    }

    #[test]
    fn every_valid_request_in_the_wire_corpus_is_read() {
        for (name, bytes, body) in wire::corpus::requests_valid() {
            let (request, answer) = exchange(&bytes);
            let request = request.unwrap_or_else(|| panic!("{name}: answered {answer:?}"));
            assert_eq!(request.body, body, "{name}");
            assert!(answer.is_empty(), "{name}: {answer:?}");
        }
    }

    #[test]
    fn every_malformed_request_in_the_wire_corpus_gets_a_400() {
        for (name, bytes) in wire::corpus::requests_malformed() {
            let (request, answer) = exchange(&bytes);
            assert!(request.is_none(), "{name}: was read");
            assert!(
                answer.starts_with("HTTP/1.1 400 "),
                "{name}: answered {answer:?}"
            );
        }
    }

    #[test]
    fn content_length_with_transfer_encoding_is_refused_not_guessed() {
        let (request, answer) = exchange(
            b"POST /openai/v1/responses HTTP/1.1\r\nContent-Length: 4\r\n\
              Transfer-Encoding: chunked\r\n\r\n0\r\n\r\nGET /smuggled HTTP/1.1\r\n\r\n",
        );
        assert!(request.is_none());
        assert!(answer.starts_with("HTTP/1.1 400 "), "{answer:?}");
        assert!(answer.contains("Transfer-Encoding"), "{answer:?}");
    }

    #[test]
    fn a_response_is_kept_for_the_audit_only_when_asked_and_cut_once_at_a_chunk() {
        let body = br#"{"content":[{"type":"tool_use","name":"Read"}],"stop_reason":"tool_use","usage":{"input_tokens":1,"output_tokens":2}}"#;
        let mut plain = Reading::new(Api::Anthropic, false, false);
        plain.feed(body);
        let done = plain.finish();
        assert_eq!(done.kept, None);
        assert_eq!(done.observed.tool_uses, ["Read"]);
        assert_eq!(done.tokens.map(|t| t.output), Some(2));
        let mut keeping = Reading::new(Api::Anthropic, false, true);
        keeping.feed(&body[..10]);
        keeping.feed(&body[10..]);
        let done = keeping.finish();
        assert_eq!(done.kept.as_deref(), Some(&body[..]));
        assert!(!done.truncated);
        // A chunk that would pass the limit is dropped, and so is every
        // chunk after it, however small: the kept bytes are a prefix.
        let mut long = Reading::new(Api::Anthropic, true, true);
        let first = vec![b':'; audit::MAX_RESPONSE / 2 + 1];
        long.feed(&first);
        long.feed(&first);
        long.feed(b": small\n");
        let done = long.finish();
        assert!(done.truncated);
        assert_eq!(done.kept.map(|k| k.len()), Some(first.len()));
        assert_eq!(done.observed.bytes, 2 * first.len() as u64 + 8);
    }

    /// What a harness might send: its credentials, hop-by-hop headers, its
    /// provider's own, and the attribution headers a control plane reads,
    /// forged, in other letter cases and repeated.
    fn harness_request() -> Request {
        let headers = [
            ("Host", "127.0.0.1:4100"),
            ("Content-Type", "application/json"),
            ("Content-Length", "2"),
            ("x-api-key", "the-turn-token"),
            ("Authorization", "Bearer the-turn-token"),
            ("anthropic-version", "2023-06-01"),
            ("anthropic-beta", "tools-1"),
            ("X-Client-Request-Id", "forged-1"),
            ("x-client-request-id", "forged-2"),
            ("X-AIPLEX-TAGS", "by_branch=forged"),
            ("x-aiplex-tags", "by_turn=9"),
            ("X-AIPlex-Other", "forged"),
            (
                "traceparent",
                "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01",
            ),
            (
                "TraceParent",
                "00-11111111111111111111111111111111-2222222222222222-01",
            ),
            ("tracestate", "vendor=forged"),
            ("X-Request-Id", "forged-request"),
            ("Accept-Encoding", "gzip"),
            ("Connection", "keep-alive"),
            ("User-Agent", "harness/1"),
            ("X-Branchyard-Gateway", "forged"),
            ("Proxy-Authorization", "Basic forged"),
            ("api-key", "forged"),
            ("X-Stainless-Lang", "python"),
        ];
        Request {
            method: "POST".into(),
            target: "/anthropic/v1/messages".into(),
            headers: headers
                .iter()
                .map(|(n, v)| ((*n).to_owned(), (*v).to_owned()))
                .collect(),
            body: b"{}".to_vec(),
        }
    }

    fn plain(api: Api, header: Option<&str>) -> Backend {
        Backend {
            name: "b".into(),
            api,
            url: "http://127.0.0.1:1".into(),
            key: None,
            header: header.map(str::to_owned),
            compat: Compat::Off,
            control_plane: None,
            auth: None,
            audience: None,
            token_proxy: None,
            allowed_routes: Vec::new(),
        }
    }

    fn governed(api: Api) -> Backend {
        Backend {
            control_plane: Some(super::super::ControlPlane::Aiplex),
            ..plain(api, None)
        }
    }

    /// What the gateway would tell a control plane about a call.
    fn attribution() -> Attribution {
        Attribution {
            client_request_id: "0123456789abcdefABCDEF".into(),
            tags: tags("app/fix-login", 3, "claude-code"),
            traceparent: Some("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01".into()),
        }
    }

    fn pairs(headers: &[(String, String)]) -> Vec<(&str, &str)> {
        headers
            .iter()
            .map(|(n, v)| (n.as_str(), v.as_str()))
            .collect()
    }

    #[test]
    fn a_plain_backend_is_sent_exactly_the_headers_it_always_was() {
        // Pinned before control planes existed: everything the harness sent
        // but its credentials, hop-by-hop headers, `Accept-Encoding` and
        // Branchyard's own, in its order, then the backend's key.
        let passed = [
            ("Content-Type", "application/json"),
            ("anthropic-version", "2023-06-01"),
            ("anthropic-beta", "tools-1"),
            ("X-Client-Request-Id", "forged-1"),
            ("x-client-request-id", "forged-2"),
            ("X-AIPLEX-TAGS", "by_branch=forged"),
            ("x-aiplex-tags", "by_turn=9"),
            ("X-AIPlex-Other", "forged"),
            (
                "traceparent",
                "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01",
            ),
            (
                "TraceParent",
                "00-11111111111111111111111111111111-2222222222222222-01",
            ),
            ("tracestate", "vendor=forged"),
            ("X-Request-Id", "forged-request"),
            ("User-Agent", "harness/1"),
            ("X-Stainless-Lang", "python"),
            ("Accept-Encoding", "identity"),
        ];
        let request = harness_request();
        let with = |last: (&'static str, &'static str)| {
            let mut all = passed.to_vec();
            all.push(last);
            all
        };
        let sent = upstream_headers(
            &request,
            &plain(Api::Anthropic, None),
            "sk-key",
            &attribution(),
        );
        assert_eq!(pairs(&sent), with(("x-api-key", "sk-key")));
        let sent = upstream_headers(
            &request,
            &plain(Api::Openai, None),
            "sk-key",
            &attribution(),
        );
        assert_eq!(pairs(&sent), with(("Authorization", "Bearer sk-key")));
        let sent = upstream_headers(
            &request,
            &plain(Api::Generic, None),
            "sk-key",
            &attribution(),
        );
        assert_eq!(pairs(&sent), with(("Authorization", "Bearer sk-key")));
        let sent = upstream_headers(
            &request,
            &plain(Api::Generic, Some("AUTHORIZATION")),
            "sk-key",
            &attribution(),
        );
        assert_eq!(pairs(&sent), with(("Authorization", "Bearer sk-key")));
        let sent = upstream_headers(
            &request,
            &plain(Api::Generic, Some("x-key")),
            "sk-key",
            &attribution(),
        );
        assert_eq!(pairs(&sent), with(("x-key", "sk-key")));
    }

    #[test]
    fn a_control_plane_gets_a_bearer_and_the_gateways_attribution_never_the_harnesses() {
        // Whatever the harness sent as attribution, in any letter case and
        // however often, is dropped; the gateway's own follows the key.
        let passed = [
            ("Content-Type", "application/json"),
            ("anthropic-version", "2023-06-01"),
            ("anthropic-beta", "tools-1"),
            ("User-Agent", "harness/1"),
            ("Accept-Encoding", "identity"),
            ("Authorization", "Bearer aiplex-token"),
            ("X-Client-Request-Id", "0123456789abcdefABCDEF"),
            (
                "X-AIPlex-Tags",
                "by_branch=app/fix-login,by_turn=3,by_harness=claude-code",
            ),
            (
                "traceparent",
                "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
            ),
        ];
        let request = harness_request();
        for api in [Api::Anthropic, Api::Openai] {
            let sent = upstream_headers(&request, &governed(api), "aiplex-token", &attribution());
            assert_eq!(pairs(&sent), passed, "{api}");
            // One credential, a bearer token, on both APIs.
            assert!(!sent
                .iter()
                .any(|(n, _)| n.eq_ignore_ascii_case("x-api-key")));
        }
        // No tags fit and no trace context: neither header is sent, and the
        // call's id still is.
        let bare = Attribution {
            client_request_id: "id-1".into(),
            tags: None,
            traceparent: None,
        };
        let sent = upstream_headers(&request, &governed(Api::Openai), "k", &bare);
        let names: Vec<&str> = sent.iter().map(|(n, _)| n.as_str()).collect();
        assert!(names.contains(&"X-Client-Request-Id"), "{names:?}");
        for gone in ["X-AIPlex-Tags", "traceparent", "tracestate", "X-Request-Id"] {
            assert!(
                !names.iter().any(|n| n.eq_ignore_ascii_case(gone)),
                "{gone}: {names:?}"
            );
        }
    }

    #[test]
    fn a_control_plane_is_sent_only_the_harness_headers_its_api_needs() {
        let mut request = harness_request();
        for (name, value) in [
            ("X-Goog-Iap-Jwt-Assertion", "forged"),
            ("x-goog-api-key", "forged"),
            ("Cookie", "a=b"),
            ("Forwarded", "for=x"),
            ("X-Forwarded-For", "203.0.113.9"),
            ("X-REAL-IP", "203.0.113.9"),
            ("X-Tenant", "t"),
            ("x-user", "u"),
            ("OpenAI-Beta", "assistants=v2"),
            ("Idempotency-Key", "idem-1"),
            ("Accept", "application/json"),
            ("Content-Encoding", "identity"),
        ] {
            request.headers.push((name.to_owned(), value.to_owned()));
        }
        let sent = upstream_headers(&request, &governed(Api::Openai), "k", &attribution());
        let names: Vec<String> = sent.iter().map(|(n, _)| n.to_ascii_lowercase()).collect();
        assert_eq!(
            names,
            [
                "content-type",
                "anthropic-version",
                "anthropic-beta",
                "user-agent",
                "openai-beta",
                "idempotency-key",
                "accept",
                "accept-encoding",
                "authorization",
                "x-client-request-id",
                "x-aiplex-tags",
                "traceparent",
            ]
        );
        // Values as the harness sent them.
        let value = |name: &str| {
            sent.iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(value("anthropic-beta"), Some("tools-1"));
        assert_eq!(value("openai-beta"), Some("assistants=v2"));
        for name in CONTROL_PLANE_REQUEST_HEADERS {
            assert!(to_control_plane(&name.to_ascii_uppercase()), "{name}");
        }
        assert!(!to_control_plane("x-forwarded-for"));
    }

    #[test]
    fn only_what_an_sdk_reads_of_a_control_planes_answer_reaches_the_harness() {
        for name in [
            "Content-Type",
            "Cache-Control",
            "Retry-After",
            "retry-after-ms",
            "x-should-retry",
            "request-id",
            "X-Request-Id",
            "anthropic-ratelimit-tokens-remaining",
            "x-ratelimit-limit-requests",
            "x-codex-primary-used-percent",
        ] {
            assert!(from_control_plane(name), "{name}");
        }
        for name in [
            "Set-Cookie",
            "Link",
            "Content-Location",
            "Location",
            "Via",
            "Server",
            "WWW-Authenticate",
            "X-Aiplex-Request-Id",
            "X-Aiplex-Error-Code",
            "Alt-Svc",
            "Strict-Transport-Security",
        ] {
            assert!(!from_control_plane(name), "{name}");
        }
        for status in [300, 301, 302, 303, 307, 308] {
            assert!(redirect(status), "{status}");
        }
        for status in [200, 204, 304, 400, 429, 503] {
            assert!(!redirect(status), "{status}");
        }
    }

    #[test]
    fn a_relayed_header_is_checked_for_the_key_a_url_its_length_and_its_grammar() {
        let key = "aiplex-token-123456";
        let host = "aiplex.example";
        for (name, value) in [
            ("Content-Type", "text/event-stream"),
            ("Content-Type", "application/json; charset=utf-8"),
            ("Cache-Control", "no-cache"),
            ("Retry-After", "30"),
            ("Retry-After", "Wed, 21 Oct 2099 07:28:00 GMT"),
            ("retry-after-ms", "2500"),
            ("x-request-id", "req-17:a_b.C"),
            ("x-should-retry", "false"),
            ("request-id", "req_011CS"),
            ("x-ratelimit-remaining-tokens", "1000"),
        ] {
            assert!(relayable(name, value, key, host), "{name}: {value}");
        }
        let long = "r".repeat(MAX_RELAYED_VALUE + 1);
        for (name, value) in [
            ("X-Request-Id", "https://elsewhere.example/x?t=1"),
            ("X-Request-Id", "aiplex-token-123456"),
            (
                "Content-Type",
                "application/json; boundary=aiplex-token-123456",
            ),
            ("x-ratelimit-aiplex-token-123456", "1"),
            (
                "anthropic-ratelimit-requests-reset",
                "https://aiplex.example/reset",
            ),
            ("request-id", "at AIPLEX.EXAMPLE"),
            ("request-id", long.as_str()),
            ("request-id", "tab\there"),
            ("Retry-After", "1000000000000"),
            ("Retry-After", "86401"),
            ("Retry-After", "soon"),
            ("retry-after-ms", "-1"),
            ("retry-after-ms", "1e12"),
            ("retry-after-ms", "1500.5"),
            ("Retry-After", "Wed, 21 Oct 2015 07:28:00 GMT"),
            ("x-request-id", "//console.other-aiplex.example/path"),
            ("x-request-id", "data:text/html,secret"),
            ("x-request-id", "10.1.2.3:8080"),
            ("request-id", "10.1.2.3"),
            ("request-id", "[::1]:443"),
            ("request-id", "a b"),
            ("x-should-retry", "maybe"),
            ("Content-Type", "json"),
            ("Server", "aiplex"),
        ] {
            assert!(!relayable(name, value, key, host), "{name}: {value}");
        }
        // One of each name: a name sent twice is dropped, and a content type
        // dropped makes the answer a failure.
        let mut twice = vec![
            ("Content-Type".to_owned(), "application/json".to_owned()),
            ("content-type".to_owned(), "text/event-stream".to_owned()),
            ("Retry-After".to_owned(), "3".to_owned()),
        ];
        let why = hide_control_plane(&mut twice, key, host).unwrap_err();
        assert!(why.contains("Content-Type"), "{why}");
        assert_eq!(pairs(&twice), [("Retry-After", "3")]);
        let mut fine = vec![("Content-Type".to_owned(), "text/event-stream".to_owned())];
        assert_eq!(hide_control_plane(&mut fine, key, host), Ok(()));
        let mut untyped = vec![("Retry-After".to_owned(), "3".to_owned())];
        assert_eq!(hide_control_plane(&mut untyped, key, host), Ok(()));
        // A coding other than identity is named; identity and none are not.
        let coded = |v: &str| encoded(&[("Content-Encoding".to_owned(), v.to_owned())]);
        assert_eq!(coded("gzip").as_deref(), Some("gzip"));
        assert_eq!(coded(" Deflate ").as_deref(), Some("deflate"));
        assert_eq!(coded("identity"), None);
        assert_eq!(encoded(&[]), None);
        assert!(!from_control_plane("content-encoding"));
        assert!(!to_control_plane("content-encoding"));
    }

    #[test]
    fn a_harness_header_value_over_the_cap_is_not_sent_to_a_control_plane() {
        let mut request = harness_request();
        request
            .headers
            .push(("Idempotency-Key".into(), "k".repeat(5_000)));
        request.headers.retain(|(n, _)| n != "User-Agent");
        request
            .headers
            .push(("User-Agent".into(), "u".repeat(20_000)));
        let sent = upstream_headers(&request, &governed(Api::Openai), "k", &attribution());
        for name in ["idempotency-key", "user-agent"] {
            assert!(
                !sent.iter().any(|(n, _)| n.eq_ignore_ascii_case(name)),
                "{name}"
            );
        }
        // A plain backend is sent them as before.
        let sent = upstream_headers(&request, &plain(Api::Openai, None), "k", &attribution());
        assert!(sent
            .iter()
            .any(|(n, v)| n == "User-Agent" && v.len() == 20_000));
    }

    #[test]
    fn an_answer_holding_the_credential_is_withheld_wherever_it_is() {
        let key = "aiplex-token-123";
        assert_eq!(withhold(b"{\"error\": \"no\"}", key, false), None);
        for body in [
            &b"Bearer aiplex-token-123"[..],
            b"{\"message\": \"you sent aiplex-token-123\"}",
            b"aiplex-token-123",
        ] {
            let why = withhold(body, key, false).unwrap();
            assert!(why.contains("held the credential"), "{why}");
        }
        // A prefix of it is not it; a body too large to check is withheld.
        assert_eq!(withhold(b"aiplex-token-12", key, false), None);
        let why = withhold(b"fine", key, true).unwrap();
        assert!(why.contains("too large"), "{why}");
        // What the codec makes of a byte that is not UTF-8 is not an id.
        let odd = vec![("X-Aiplex-Request-Id".to_owned(), "req\u{fffd}1".to_owned())];
        assert_eq!(Verdict::of(&governed(Api::Openai), &odd).request_id, None);
    }

    #[test]
    fn tags_name_the_branch_turn_and_harness_and_leave_out_what_does_not_fit() {
        // A turn past 2^31 is a number like any other.
        assert_eq!(
            tags("b", u32::MAX, "h").as_deref(),
            Some("by_branch=b,by_turn=4294967295,by_harness=h")
        );
        assert_eq!(
            tags("app/fix-login", 3, "claude-code").as_deref(),
            Some("by_branch=app/fix-login,by_turn=3,by_harness=claude-code")
        );
        // Every character the contract allows, and 64 of them.
        let allowed = "Az09_.:/@+() -";
        assert_eq!(
            tags(allowed, 1, "h").as_deref(),
            Some("by_branch=Az09_.:/@+() -,by_turn=1,by_harness=h")
        );
        let longest = "b".repeat(64);
        assert_eq!(
            tags(&longest, 1, "h"),
            Some(format!("by_branch={longest},by_turn=1,by_harness=h"))
        );
        // >64 valid tag bytes: safely shortened with a deterministic 8-char
        // hash suffix instead of silently dropping `by_branch`.
        let long = "b".repeat(65);
        let long_tags = tags(&long, 1, "h").unwrap();
        let branch_val = long_tags
            .split(',')
            .find_map(|part| part.strip_prefix("by_branch="))
            .unwrap();
        assert_eq!(branch_val.len(), MAX_TAG_VALUE, "{branch_val}");
        assert!(branch_val.starts_with(&"b".repeat(55)), "{branch_val}");
        assert!(tag_value_ok(branch_val), "{branch_val}");
        assert!(
            long_tags.ends_with(",by_turn=1,by_harness=h"),
            "{long_tags}"
        );
        // Distinct long names get distinct hash suffixes.
        let long_other = format!("{}c", "b".repeat(64));
        assert_ne!(tags(&long, 1, "h"), tags(&long_other, 1, "h"));
        // Invalid characters or whitespace-only values are omitted.
        for bad in [
            "fix,login",
            "a=b",
            "été",
            "tab\tbranch",
            "x\"y",
            "a;b",
            "a#b",
            "",
            "   ",
        ] {
            assert_eq!(
                tags(bad, 2, "codex").as_deref(),
                Some("by_turn=2,by_harness=codex"),
                "{bad:?}"
            );
        }
        // `by_dag` correlates every branch in a delegation tree back to its root.
        assert_eq!(
            tags_with_dag("worker-a", 1, "claude-code", Some("root")).as_deref(),
            Some("by_branch=worker-a,by_turn=1,by_harness=claude-code,by_dag=root")
        );
        assert_eq!(tags("b", 7, "").as_deref(), Some("by_branch=b,by_turn=7"));
        // Nothing fits: no header.
        assert_eq!(fit_tags(&[("by_branch", ""), ("by_harness", "a,b")]), None);
        // Over 512 bytes, keys go from the end until it fits.
        let value = "v".repeat(64);
        let many: Vec<(String, &str)> = (0..9)
            .map(|i| (format!("key{i}"), value.as_str()))
            .collect();
        let pairs: Vec<(&str, &str)> = many.iter().map(|(k, v)| (k.as_str(), *v)).collect();
        let fitted = fit_tags(&pairs).unwrap();
        assert!(fitted.len() <= 512, "{}", fitted.len());
        assert_eq!(fitted.split(',').count(), 7);
        assert!(
            fitted.starts_with("key0=") && fitted.contains("key6=") && !fitted.contains("key7=")
        );
    }

    #[test]
    fn the_calls_id_and_what_a_control_plane_answers_are_checked_against_the_contract() {
        // Every id the gateway makes fits the contract's alphabet and length.
        for _ in 0..200 {
            let id = keys::random_id().unwrap();
            assert!(request_id_ok(&id), "{id}");
        }
        assert!(request_id_ok("req-17"));
        assert!(request_id_ok("A-z_0.9:x"));
        assert!(request_id_ok(&"a".repeat(128)));
        for bad in ["", " ", "a b", "a/b", "é", "a\"b"] {
            assert!(!request_id_ok(bad), "{bad:?}");
        }
        assert!(!request_id_ok(&"a".repeat(129)));
        assert!(error_code_ok("QUOTA_BUDGET_EXHAUSTED"));
        assert!(error_code_ok("NO_BACKEND_AVAILABLE"));
        assert!(error_code_ok(&"A".repeat(64)));
        for bad in ["", "quota", "Quota_X", "A-B", "A B", "É"] {
            assert!(!error_code_ok(bad), "{bad:?}");
        }
        assert!(!error_code_ok(&"A".repeat(65)));
        assert!(traceparent_ok(
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"
        ));
        for bad in [
            "",
            "01-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
            "00-4BF92F3577B34DA6A3CE929D0E0E4736-00f067aa0ba902b7-01",
            "00-00000000000000000000000000000000-00f067aa0ba902b7-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-0000000000000000-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01-extra",
            "00-4bf92f3577b34da6a3ce929d0e0e473-00f067aa0ba902b7-01",
        ] {
            assert!(!traceparent_ok(bad), "{bad:?}");
        }
    }

    #[test]
    fn a_control_planes_answer_is_read_for_its_id_and_its_code() {
        let headers = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
            pairs
                .iter()
                .map(|(n, v)| ((*n).to_owned(), (*v).to_owned()))
                .collect()
        };
        let refused = headers(&[
            ("x-aiplex-request-id", "req-17"),
            ("X-AIPLEX-ERROR-CODE", "QUOTA_BUDGET_EXHAUSTED"),
        ]);
        let verdict = Verdict::of(&governed(Api::Anthropic), &refused);
        assert_eq!(
            verdict,
            Verdict {
                request_id: Some("req-17".into()),
                error_code: Some("QUOTA_BUDGET_EXHAUSTED".into()),
                decided: true,
            }
        );
        assert_eq!(
            verdict.reason(&governed(Api::Anthropic)),
            "refused by aiplex (QUOTA_BUDGET_EXHAUSTED)"
        );
        // A plain backend's answer is not read for them, and decides nothing.
        assert_eq!(
            Verdict::of(&plain(Api::Anthropic, None), &refused),
            Verdict::default()
        );
        // A value that does not fit is not kept, but the header still makes
        // the answer the control plane's decision.
        let odd = headers(&[
            ("X-Aiplex-Request-Id", "has space"),
            ("X-Aiplex-Error-Code", "quota exhausted"),
        ]);
        let verdict = Verdict::of(&governed(Api::Openai), &odd);
        assert_eq!(
            verdict,
            Verdict {
                request_id: None,
                error_code: None,
                decided: true,
            }
        );
        assert_eq!(
            verdict.reason(&governed(Api::Openai)),
            "refused by aiplex (an error code that is not one)"
        );
        // An answer without the code is not a decision.
        let relayed = headers(&[("X-Aiplex-Request-Id", "req-18"), ("Retry-After", "3")]);
        let verdict = Verdict::of(&governed(Api::Openai), &relayed);
        assert!(!verdict.decided);
        assert_eq!(verdict.request_id.as_deref(), Some("req-18"));
        // Only what an SDK reads is kept: not what would point the harness
        // at the control plane, nor the control plane's own headers.
        let mut answer = headers(&[
            ("Retry-After", "30"),
            (
                "WWW-Authenticate",
                "Bearer resource_metadata=\"https://aiplex.test/x\"",
            ),
            ("X-Aiplex-Request-Id", "req-19"),
        ]);
        hide_control_plane(&mut answer, "aiplex-token-123456", "aiplex.test").unwrap();
        assert_eq!(pairs(&answer), [("Retry-After", "30")]);
    }

    #[test]
    fn a_signed_token_lives_an_hour_at_most_and_never_past_the_deadline() {
        let now = 1_800_000_000;
        let turn = |deadline_ms: Option<u64>| Signing {
            issuer: "https://by.example.com",
            tenant: "acme",
            by_branch: "app/fix",
            by_dag: Some("app/root"),
            subject: "alice@acme.example",
            turn: 3,
            deadline_ms,
        };
        for deadline in [None, Some((now + 10 * 3600) * 1000)] {
            let claims = signed_claims(&turn(deadline), "https://aiplex.example.com", now).unwrap();
            assert_eq!(claims.exp - claims.iat, SIGNED_TOKEN_SECS);
        }
        let claims = signed_claims(&turn(Some((now + 600) * 1000)), "a", now).unwrap();
        assert_eq!(claims.exp, now + 600);
        // A deadline already past, or now: no token at all.
        for past in [now - 5, now] {
            let why = signed_claims(&turn(Some(past * 1000)), "a", now).unwrap_err();
            assert!(why.contains("deadline has passed"), "{why}");
        }
        let claims = signed_claims(&turn(Some((now + 1) * 1000)), "a", now).unwrap();
        assert_eq!(claims.exp, now + 1);
        let claims = signed_claims(&turn(None), "https://aiplex.example.com", now).unwrap();
        assert_eq!(claims.sub, "branchyard:acme");
        assert_eq!(claims.by_tenant, "acme");
        assert_eq!(claims.by_branch, "app/fix");
        assert_eq!(claims.by_dag.as_deref(), Some("app/root"));
        assert_eq!(claims.by_actor.as_deref(), Some("alice@acme.example"));
        assert_eq!(
            claims.act,
            Some(keys::ActorClaim {
                sub: "alice@acme.example".into()
            })
        );
        assert_eq!(claims.by_turn, "3");
        assert_eq!(claims.by_purpose.as_deref(), Some("aiplex"));
        assert!(claims.by_grants.is_empty() && claims.by_models.is_none());
        assert!(claims.by_network.is_none() && claims.by_delegation.is_none());
        assert!(claims.by_manifest.is_none());
        // Blank subject omits by_actor and act.
        let anonymous = Signing {
            by_dag: None,
            subject: "   ",
            ..turn(None)
        };
        let anon_claims = signed_claims(&anonymous, "https://aiplex.example.com", now).unwrap();
        assert_eq!(anon_claims.by_dag, None);
        assert_eq!(anon_claims.by_actor, None);
        assert_eq!(anon_claims.act, None);
        // Two tokens, two ids.
        let again = signed_claims(&turn(None), "https://aiplex.example.com", now).unwrap();
        assert_ne!(claims.jti, again.jti);
        // A tenant AIPlex cannot name: no token.
        let odd = Signing {
            tenant: "acme corp",
            ..turn(None)
        };
        let why = signed_claims(&odd, "a", now).unwrap_err();
        assert!(why.contains("cannot be named"), "{why}");
    }

    #[test]
    fn a_signed_token_is_reused_until_it_is_close_to_expiry() {
        let tokens = SignedTokens::default();
        let mut minted = 0;
        let mut mint = |exp: u64| {
            minted += 1;
            let token = format!("token-{minted}");
            move || -> Result<Minted, String> { Ok((token, exp, false)) }
        };
        let now = 1_000;
        assert_eq!(tokens.get("aud", now, mint(now + 3600)).unwrap(), "token-1");
        // Reused while more than RENEW_BEFORE_SECS is left.
        assert_eq!(tokens.get("aud", now + 10, mint(0)).unwrap(), "token-1");
        let last = now + 3600 - RENEW_BEFORE_SECS - 1;
        assert_eq!(tokens.get("aud", last, mint(0)).unwrap(), "token-1");
        // Then replaced, before it expires.
        let renew = now + 3600 - RENEW_BEFORE_SECS;
        assert_eq!(
            tokens.get("aud", renew, mint(renew + 3600)).unwrap(),
            "token-4"
        );
        // Another audience has its own.
        assert_eq!(
            tokens.get("other", renew, mint(renew + 3600)).unwrap(),
            "token-5"
        );
        // A signer that fails gives no token, and keeps none.
        let failed = tokens.get("third", renew, || Err("kms down".to_owned()));
        assert_eq!(failed.unwrap_err(), "kms down");
        // A token the turn's deadline cut short is kept until it expires
        // (a new one would expire no later), then replaced.
        let capped = SignedTokens::default();
        let short = || -> Result<Minted, String> { Ok(("short-1".into(), 1_100, true)) };
        assert_eq!(capped.get("aud", 1_000, short).unwrap(), "short-1");
        let again = || -> Result<Minted, String> { Ok(("short-2".into(), 1_200, true)) };
        assert_eq!(capped.get("aud", 1_099, again).unwrap(), "short-1");
        let after = || -> Result<Minted, String> { Ok(("short-3".into(), 1_200, true)) };
        assert_eq!(capped.get("aud", 1_100, after).unwrap(), "short-3");
    }

    #[test]
    fn a_connection_that_sends_nothing_is_not_answered() {
        let (request, answer) = exchange(b"");
        assert!(request.is_none());
        assert!(answer.is_empty());
    }

    #[test]
    fn genai_and_businessaicode_routes_models_headers_and_retry_after_work() {
        assert_eq!(
            route("/genai/v1beta/models/gemini-2.5-pro:generateContent"),
            Some((
                Api::Genai,
                "/v1beta/models/gemini-2.5-pro:generateContent".into(),
                None
            ))
        );
        assert_eq!(
            route("/google-businessaicode/v1beta/projects/p/locations/global:generateContent"),
            Some((
                Api::BusinessAiCode,
                "/v1beta/projects/p/locations/global:generateContent".into(),
                None
            ))
        );
        assert_eq!(
            route("/businessaicode/v1alpha:fetchLicenses"),
            Some((Api::BusinessAiCode, "/v1alpha:fetchLicenses".into(), None))
        );
        for (method, path) in [
            ("GET", "/v1beta/models"),
            ("POST", "/v1beta/models/gemini-2.5-pro:generateContent"),
            (
                "POST",
                "/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse",
            ),
            (
                "POST",
                "/v1beta1/projects/p/locations/l/publishers/google/models/gemini-2.5-flash:generateContent",
            ),
            (
                "POST",
                "/v1/projects/p/locations/l/publishers/google/models/gemini-2.5-flash:generateContent",
            ),
            ("POST", "/v1beta/projects/p/locations/global:generateContent"),
            ("GET", "/v1alpha/projects/p/locations/global:fetchQuotaStatus"),
            ("GET", "/v1alpha:fetchLicenses"),
            ("GET", "/v1beta:fetchLicenses"),
            ("POST", "/v1main:recordTelemetry"),
        ] {
            assert!(listed_route(Api::Genai, method, path), "{method} {path}");
            assert!(
                listed_route(Api::BusinessAiCode, method, path),
                "{method} {path}"
            );
        }
        for (method, path) in [
            ("POST", "/mcp"),
            ("POST", "/v1beta/models/:generateContent"),
            ("POST", "/v1beta/models/gemini-2.5-pro:"),
            ("POST", "/v0.1/servers:list"),
            ("DELETE", "/v1beta/models/gemini-2.5-pro"),
        ] {
            assert!(!listed_route(Api::Genai, method, path), "{method} {path}");
        }
        assert_eq!(
            extract_request_model(
                Api::Genai,
                "/v1beta/models/gemini-2.5-pro:generateContent",
                Some(&json!({"contents": []}))
            ),
            "gemini-2.5-pro"
        );
        assert_eq!(
            extract_request_model(
                Api::BusinessAiCode,
                "/v1beta/projects/p/locations/global:generateContent",
                Some(&json!({"aicode": {"experience": "models/gemini-2.5-pro"}, "contents": []}))
            ),
            "gemini-2.5-pro"
        );
        assert!(is_model_less_control_rpc(
            Api::BusinessAiCode,
            "GET",
            "/v1alpha:fetchLicenses"
        ));
        assert!(is_model_less_control_rpc(
            Api::BusinessAiCode,
            "POST",
            "/v1main:recordTelemetry"
        ));
        // x-goog-api-key accepted locally and stripped upstream; token-proxy sends no Authorization.
        let req = Request {
            method: "POST".into(),
            target: "/genai/v1beta/models/gemini-2.5-pro:generateContent".into(),
            headers: vec![
                ("Content-Type".into(), "application/json".into()),
                ("x-goog-api-key".into(), "turn-secret".into()),
            ],
            body: b"{}".to_vec(),
        };
        assert_eq!(presented(&req), Some("turn-secret"));
        let mut tp_backend = governed(Api::Genai);
        tp_backend.auth = Some(super::super::BackendAuth::TokenProxy);
        let tp_headers = upstream_headers(&req, &tp_backend, "", &attribution());
        assert!(!tp_headers
            .iter()
            .any(|(n, _)| n.eq_ignore_ascii_case("authorization")
                || n.eq_ignore_ascii_case("x-goog-api-key")));
        let plain_genai =
            upstream_headers(&req, &plain(Api::Genai, None), "goog-k", &attribution());
        assert!(plain_genai
            .iter()
            .any(|(n, v)| n == "x-goog-api-key" && v == "goog-k"));
        assert!(!plain_genai.iter().any(|(_, v)| v == "turn-secret"));
        // Retry-After fractional and ms parsing.
        assert_eq!(
            parse_retry_after_seconds(&[("Retry-After".into(), "1.5".into())]),
            Some(1.5)
        );
        assert_eq!(
            parse_retry_after_seconds(&[("retry-after-ms".into(), "2500".into())]),
            Some(2.5)
        );
        assert!(retry_after_ok("1.5"));
        // Custom tags merge with built-in by_* and sj_run winning.
        let mut extra = std::collections::BTreeMap::new();
        extra.insert("env".into(), "prod".into());
        extra.insert("by_branch".into(), "forged".into());
        extra.insert("sj_run".into(), "forged".into());
        assert_eq!(
            tags_full("main-task", 2, "gemini-cli", Some("root"), Some("run-9"), &extra).as_deref(),
            Some("by_branch=main-task,by_turn=2,by_harness=gemini-cli,by_dag=root,sj_run=run-9,env=prod")
        );
    }
}
