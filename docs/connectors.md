# Connectors

A harness on a branch often needs GitHub, Slack, Linear, Google or an internal API. Branchyard does not give it MCP server configurations or upstream credentials. It gives it a **skill and an SDK per granted connector**, and one gateway to call them through. The harness writes code (bash, Python, TypeScript) against the SDK; the gateway holds every upstream authorization, enforces what the branch was granted, and records each call.

Connectors are compiled by [Anvil](https://github.com/vamsiramakrishnan/anvil) (Apache-2.0): from an API contract (OpenAPI, GraphQL, gRPC, SOAP, Discovery, OData) or an existing MCP server (adopted as a source, ADR-0016 there), Anvil produces one reviewed model (AIR) and projects it into a skill, a CLI, SDKs and an MCP server that agree on what each operation does.

Status: **built on both sides, tested end to end against Anvil's gateway; not yet used by a real harness.** This page is the contract both repositories build to; each section says which side owns it. [Branchyard side](#branchyard-side) says what Branchyard built and how to use it, [Anvil side](#anvil-side) where Anvil's implementation refines the contract, and [What is not done](#what-is-not-done) what remains.

## Layers

Each layer owns one idea and treats the next as a contract. None reaches past its neighbour.

| Layer | Owns | Exposes | Never knows about |
|---|---|---|---|
| Upstream | APIs and third-party MCP servers | Their own protocols | Anything of ours |
| Anvil compiler | What an operation means: effect, idempotency, confirmation, auth type, approval | A content-hashed AIR bundle and its projections | Harnesses, branches, people |
| Anvil gateway | Acting on upstreams: the credential vault, connect flows, grant enforcement, confirmations, rate and spend limits, audit | `call(principal, operation, input)` over MCP Streamable HTTP | Git, branches, tasks |
| Branchyard access broker | Who may do what: each branch's grant, a signed short-lived token per turn, narrower grants for children | A JWT the gateway verifies against Branchyard's JWKS | Upstream APIs and credentials |
| Branchyard provisioning | What lands in the harness home: the index, the granted skills, the CLIs and SDKs, two variables | Files and environment | Operation semantics |
| Harness | Doing the task, in code | — | Tokens, MCP, upstreams |

Identity is Branchyard's, authority over upstreams is the gateway's, and meaning is Anvil's. The index a harness reads is a convenience; the gateway enforces the grant whatever the harness tries.

## The contract

### Token (Branchyard mints, Anvil verifies)

A compact JWT signed with Ed25519 (`alg: EdDSA`), one per turn, delivered to the harness in a 0600 file and replaced every turn. Upstream tokens never leave the gateway, and the gateway never forwards this token upstream (the MCP specification forbids token passthrough).

| Claim | Value |
|---|---|
| `iss` | The yard's issuer: the server's URL, or `branchyard:local:<yard id>` locally |
| `aud` | The gateway's canonical `/mcp` URL |
| `sub` | The person the branch acts for (`local:<os user>` locally, the principal on a server) |
| `iat`, `exp`, `jti` | Issued now; expires in five minutes, never past the turn's deadline, and is [renewed](#token-renewal) while the turn runs (an hour at most when nothing renews it) |
| `by_tenant`, `by_branch`, `by_turn` | Where the call comes from, for policy and audit |
| `by_grants` | The grant, below |

A grant is a list of entries; an operation is allowed when some entry allows it:

```json
{"connector": "github", "operations": ["issues.*", "pulls.list"], "mode": "read", "account": "work"}
```

- `connector` is the bundle id the gateway serves.
- `operations` are globs over AIR operation ids; `["*"]` is every approved operation.
- `mode` is `read` (only operations AIR classifies as reads) or `write` (reads and mutations). A mutation that AIR says needs confirmation also needs `"confirm": "allow"` on the entry; otherwise the gateway refuses it with `confirmation_required`.
- `account` picks one of the person's connected accounts for that connector; omitted means their default.

Three more claims are optional, and Anvil ignores them: `by_models`, `by_network` and `by_delegation`, the turn's other scopes ([one scope](model-gateway.md#one-scope)). A turn's token carries `by_network` and `by_delegation`, and `by_models` when the branch is on the model gateway; a connect token carries none of them. The table's claims are unchanged.

A fourth, `by_manifest`, is the digest of the session's [turn manifest](#the-turn-manifest) (`blake3:<hex>`, 71 characters). Anvil's contract ([item 7](anvil-contract-v2.md#7-turn-manifest-claim-by_manifest)) records it on every audit line and does not enforce it; a token without it gives `null`. The contract's example writes the algorithm as `sha256`; the claim is opaque text of at most 256 characters, and Branchyard's value is a blake3 digest.

Keys: `kid` in the header; the public keys are a JWKS at the server's `/.well-known/jwks.json`, or locally the file `.branchyard/gateway/jwks.json`. Anvil's inbound auth gets a `branchyard` mode that reads `ANVIL_INBOUND_ISSUER`, `ANVIL_INBOUND_AUDIENCE` and `ANVIL_INBOUND_JWKS_URI` (an `https:` or `file:` URL) and accepts `EdDSA`.

### Harness environment (Branchyard sets, Anvil's CLIs and SDKs read)

| Variable | Value |
|---|---|
| `ANVIL_GATEWAY_URL` | The gateway's `/mcp` URL |
| `ANVIL_GATEWAY_TOKEN_FILE` | The 0600 file holding this turn's token |

With `ANVIL_GATEWAY_URL` set, a generated CLI or SDK sends every call to the gateway and never reads an upstream credential variable (`<SERVICE>_TOKEN` and the rest). The wire is MCP Streamable HTTP (the CLI's existing `--mcp <url>` path); that is Anvil's implementation detail, and the harness never sees it.

### Files in the harness home (Anvil packages, Branchyard places)

```
~/.branchyard/connectors/
  INDEX.md                one short entry per granted connector: what it is for, when to use it, where its skill is
  github/                 `anvil package harness` output for the bundle, gateway mode
    SKILL.md              routing and safety, kept small
    reference/            operations, errors, idempotency, workflows (read on demand)
    python/  typescript/  the SDKs
    bin/github            the CLI
  _compose/               two or more granted connectors only: `anvil connectors compose` output
    SKILL.md              when and how to span connectors with a flow
    compose.json          the catalog: every composed operation, its effect class and declared undo
    python/  typescript/  one client over the connector SDKs, and `Flow`, a DAG of their calls
```

Progressive disclosure: `INDEX.md` is what the instructions point at; a harness opens a connector's `SKILL.md` only when a task needs it, `reference/*` only for detail, and `--schema` for one operation. Only granted connectors are placed, and `INDEX.md` lists only them. Anvil provides `anvil package harness <bundle> --out <dir>`, `anvil connectors compose --out <dir> --skills-root <dir> <bundle...>` and `anvil connectors index --grants <file> --out INDEX.md <bundle...>`; Branchyard caches each package by connector ID and bundle hash.

**Spanning connectors.** When a grant names two or more connectors, the home also gets `_compose/` (Anvil's ADR-0031), and `INDEX.md` points at it. It is one client over the placed connector SDKs. Its `Flow` states a task that spans them as a DAG of calls. The meta-methods `step`, `map` and `when` build the flow; `plan` and `validate` read it, `dry_run` previews it, and `run` executes it. A run stops at the first failure. A failed run lists the declared undo of every completed write, newest first, which `compensate` runs only when the caller asks. Every step is an ordinary call to that connector's SDK, so it goes through this turn's token, grant and [effect ledger](effects.md) like any other call. The composite adds no authority.

A harness without a shell may be given the same gateway as one MCP server instead; it is a second door to the same runtime, not a second configuration.

### Connecting accounts (Anvil owns the flow, Branchyard starts it)

`by connect github [--account work]` asks the gateway for an authorization URL for the current person and opens it. The gateway runs the OAuth authorization-code flow with PKCE (or stores an API key for key-based connectors), keeps tokens encrypted at rest per `(sub, connector, account)`, refreshes them, and marks a connection `needs_reconnect` when a refresh is refused. A call for an unconnected account fails naming the connector; the connect link goes to the person, never to the model.

### Audit (Anvil writes, Branchyard shows)

The gateway appends one JSON line per call to its audit log: time, `sub`, `by_tenant`, `by_branch`, `by_turn`, connector, account, operation, decision (`allowed`, `denied`, `confirmation_required`), the grant entry that allowed it, upstream status and latency, and a hash of the redacted input. Branchyard records each line on its branch as a `connector_call` event, so `by log` and `by watch` show it.

## Branchyard side

Built in [`branchyard::connectors`](../crates/branchyard/src/connectors/mod.rs), with the grant type in [`branchyard_provision::connectors`](../crates/branchyard-provision/src/connectors.rs), `by gateway` and `by connect` in [`gateway_cmd.rs`](../crates/branchyard-cli/src/gateway_cmd.rs), and the server's part in [`branchyard-server`'s `connectors.rs`](../crates/branchyard-server/src/connectors.rs).

### Grants

A branch's grant is stored with it, in its provisioning request (`Provisioning::connectors`, a list of the contract's entries), so sends, forks, the HTTP API's `provision` object and `by --remote` carry it like the rest of the request. On the command line it is `--connector`, repeatable, on `run`, `fan`, `send`, `fork` and `spawn`:

```text
--connector CONNECTOR[@ACCOUNT][:MODE[:OPERATION,OPERATION...]]
```

| Flag | Entry |
|---|---|
| `github` or `github:read` | `{"connector": "github", "operations": ["*"], "mode": "read"}` |
| `github:write` | reads and mutations |
| `'github:write:issues.*'` | reads and mutations of the issue operations |
| `github:write+confirm:issues.create` | adds `"confirm": "allow"` |
| `github@work:read:issues.list,pulls.list` | two operations, as the `work` account |

`MODE` defaults to `read` and the operations to `*`. Operation globs are Anvil's: `*` matches any run of characters, dots included, `?` one character, and a glob may leave out the service prefix (`issues.*` matches `github.issues.list`). A connector id is the bundle's fleet id, its path under the bundle root folded to `[A-Za-z0-9_-]` (`shipping/v2` is `shipping_v2`). `confirm` is written only when it is `allow`; Anvil refuses any other value. In the SDK, `Provisioning { connectors: vec![GrantEntry::parse("github:read")?], .. }`; in a rig, a seat's `connectors = ["github:read"]`; in `branchyard.toml`, `[connectors] grants` for new branches that name none. On the wire (`provision.connectors` of a task, send or fork; a spawn's `connectors`; the MCP `spawn` tool's) an entry is the object or the flag string, `"github:write:issues.*"`, and is always written back as the object; the [Python HTTP client](sdk.md#connectors)'s `Grant` is the same entry with `Grant.parse`, `str()` and `to_json()` between the two.

What a branch holds is visible: `by inspect` prints its grant as `connectors`, `Inspection.grants` carries it on every surface (`by inspect --json`, the HTTP API, the Python modules), and it is what the branch's turns' tokens carry and the most a child of its can be given. A send that names no grant keeps the branch's; one that does replaces it (narrowed, for a delegated child).

A grant needs a home private to the branch (`--isolated` or a sandbox provider), as secrets do: a request without one is refused before a branch exists.

**From the console.** A person connects their own accounts from the console's **Settings > Tools** page and picks, per session, from the composer's **Tools** button, which connectors it may use and whether each may make changes; the server signs their connect token and calls the gateway's connect routes for them, and checks each session's connectors at admission (served, within their ceiling, connected). See [connecting from the console](server.md#connecting-from-the-console) and the [console](companion.md#tools-page).

**Narrower only.** A delegated child's grant is computed from what it asks for (`by spawn --connector`, `Spawn::connectors`, the MCP `spawn` tool's `connectors`, `branchyard.spawn(..., connectors=[...])`), else its seat's `connectors` (a seat without any gets none), else its parent's, and is always intersected with its parent's grant: each entry is cut to the operations, mode, confirmation and account both allow. An entry the parent allows nothing of is refused by name (`denied`), rather than silently dropped. A send that gives a delegated child a new grant is narrowed the same way, whoever sends it. A rig is checked when it is planned: a seat's grant must be within its parent seat's. Glob intersection is sound but not complete: when Branchyard cannot tell that one glob covers another it keeps neither, so a grant can come out narrower than strictly necessary, never wider.

### Keys and tokens

Each yard has an Ed25519 key ring: a private JSON Web Key Set, signing key first. Locally it is `.branchyard/gateway/key` (0600, in a 0700 directory), made on first use, and its public half is kept in step in `.branchyard/gateway/jwks.json`. `by gateway rotate-key [--keep N]` puts a new key first and keeps publishing N older ones (default 1), so tokens the previous key signed stay valid until they expire; `by gateway jwks` prints the public set. On a server the key file is `connectors.signing_key` (default `<data_dir>/gateway/key`) and the public set is served, without a token, at `GET /.well-known/jwks.json`. Signing is behind the `TokenSigner` trait (`sign`, `jwks`, `kid`): the key ring is one implementation, and a server can sign with [Cloud KMS](server.md#signing-with-cloud-kms) instead (`connectors.signing`), so the private key never leaves KMS. A worker never makes a key: it needs KMS or the server's own key file, and an explicit `connectors.issuer`, which a server also needs when its gateway is not on loopback ([workers](server.md#signing-on-workers)).

Each turn of a branch with a grant gets one token, a compact JWS signed with `ring`'s Ed25519 (`alg: EdDSA`, `typ: JWT`, `kid`): `iss` is `branchyard:local:<yard id>` (the id is made once, in `.branchyard/gateway/yard-id`) or the server's `connectors.issuer` (default its URL); `aud` the gateway's `/mcp` URL; `sub` `local:<user>` locally, or on a server the principal that created the branch (recorded with it and inherited by its forks and children); `exp` at most an hour after `iat` and never after the turn's deadline (`--max-minutes`); a random `jti`; `by_tenant` (`local`, or the principal's tenant); `by_branch` (the branch, or on a server `<repo>/<branch>`, so one gateway can serve several repositories); `by_turn` (the turn's number, as a string); `by_grants` (always present). A turn's token has no `by_purpose`. It also carries the turn's other scopes: `by_models` when the branch is on the [model gateway](model-gateway.md), `by_network` (the turn's network policy and a digest of it) and `by_delegation` (its depth and what it may delegate). The connector grant, models and network are the branch's request within its person's ceiling (`Yard::use_ceilings`; a server's `ceilings`). A branch without a grant gets no connector token; one on the model gateway gets a token of the same form with an empty grant for its gateway, and a turn with both gets one token for both.

The person's **connect token** is the only other kind. `by connect` mints it (`Gateway::connect_token`) with the same `iss`, `aud`, `sub` and `by_tenant`, an empty `by_grants`, empty `by_branch` and `by_turn`, `by_purpose: "connect"`, and an `exp` at most ten minutes after `iat` (`CONNECT_TTL`). The rule both sides hold to:

- The gateway's connect routes (`/connect/start`, `/connect/api-key`, `/connect/status`; the callback is bound to the person by the `state` a start made) take **only** a connect token. A turn's token is refused `403 connect_token_required` before the vault is read or written, so a harness, or a prompt injected into one, can never start a connection or replace the person's stored `(sub, connector, account)` credential.
- `/mcp` takes **only** a turn's token (or another token without `by_purpose`, such as `person_token_granted`'s): a connect token is refused `403 turn_token_required` for `tools/list` and every tool call.
- A connect token living more than ten minutes, or any other `by_purpose`, is invalid (`401`).
- A connect token goes to `anvil connect` in a 0600 file and is removed afterwards; it is never placed in a harness's home.

### The turn manifest

A session resolves what it was admitted with once, and every turn of it runs on that. The **turn manifest** (`TurnManifest`, [`manifest.rs`](../crates/branchyard/src/manifest.rs)) holds:

| Field | Value |
|---|---|
| `version` | The format, `1` |
| `actor` | `subject` and `tenant`, as in the token |
| `grants` | The connector grant, after the person's ceiling |
| `skills` | `all`, or `{"chosen": [ids]}` |
| `connectors` | Each granted connector's id and the packager's `Bundle.hash` as `digest` (empty if the gateway did not serve it), and `content`, the BLAKE3 hash of its package's files from the [tool store](tools-model.md#4-one-turn-remotely-lifecycle-and-delivery) index when the store had the entry |
| `mounted` | Every skill the session's tool tree mounts, chosen or not (`id`, `digest`, and `source` for a `repository:` or `user:` entry; a built-in entry carries none): a built-in skill's digest is the one in its tool-store path, the others' is `skillset::digest` ([skill registry, section 4](skill-registry.md#4-identity-the-manifest)); absent from a manifest resolved before they were recorded, and read from `skill_digests`, the field's name before R2 |
| `helpers` | The delegation envelope; absent when the session may not delegate |
| `models`, `network` | The model globs it may call and its network policy, as the token carries them |
| `policy_version` | The tenant's [policy version](server.md#tool-policy) at admission, `0` without a server |
| `created_at_ms` | When it was resolved |

Its **digest** is `blake3:` and the hex BLAKE3 of the manifest's canonical JSON (keys sorted, no whitespace). The engine resolves it in a session's first turn and stores it with the branch. A later turn uses the stored one when the tools are the same. It resolves a new one only when the person changes the session's tools: a send that carries a different grant, skills, helpers, models or network, or a different actor. A new bundle hash alone is not a change of tools, and neither is the time. A send that carries a newer `policy_version` (`TaskOptions::policy_version`, set by a server that has checked the session against its policy) updates that field and nothing else, so the digest changes and `created_at_ms` does not.

A branch with a private home finds the manifest at `~/.branchyard/manifest.json` (0644, written by rename, no secret), named by `BRANCHYARD_MANIFEST`. The turn's token carries the digest as `by_manifest`, the `provisioned` event as `manifest`, and a server's session view as `manifest` beside `policy_version`. `Branch::manifest()` reads it.

**Bundle digests are enforced.** Before the harness starts, a turn holds what this host would link or copy to the manifest it runs under, and a difference fails the turn `bundle_mismatch` (the failed turn's reason, and a warning event with the same text, start with that word):

- a **skill** whose digest in this build is not the recorded one, or whose tool-store entry (`skills/<name>@<digest>`) holds files that hash to something else;
- a **connector** whose bundle hash the packager serves now is not the recorded `digest`, or whose tool-store package the turn would link holds files that hash to something other than the recorded `content`.

The message names the entry, the digest admitted and the one found, for example `bundle_mismatch: connector github: the session was admitted with hash-a but this host has hash-b (the gateway's packager serves another bundle); the turn did not start`. A manifest with no digest for an entry (the gateway did not serve it when the manifest was resolved, or the store had no entry) checks nothing for it. Branchyard looks up copied packages by connector ID and bundle hash. A linked store entry with an Anvil harness.json must name the granted connector, even when the entry digest matches. A store entry is hashed once per process and again only when a stat of its files (path, size, modification time) changes, so the cost of a turn is a walk of stats, not a read of the tree. That guards against a host that holds another bundle than the one admitted, not against a writer who can set a file's time. The way past a mismatch is to admit what the host holds: change the session's tools, or wake a kept sandbox (below), either of which resolves the manifest again and records the digests it finds; or start a new session.

A turn that **wakes a kept sandbox** (`keep = "pause"`, the branch's own paused Microsandbox sandbox or Substrate actor) resolves its manifest again whatever the stored one holds, as `docs/tools-model.md` step 7 requires. A tool deselected or disallowed while the sandbox slept is gone from it: the connector packages, the skills and the tool tree are staged again for the turn's tools, and a turn with no connectors removes the packages and token an earlier turn left. The fresh manifest takes the server's policy version the claim carried. The turn's token is minted for the new manifest. No token survives the pause: before a sandbox is paused the turn stops renewing the token and removes its file, and a copied home (Substrate, a recipe) has the file removed inside the guest after the home returns.

Not done: Anvil does not check `by_manifest` (contract item 7 records it only); a package copied from the cache is not read again to compare with the store's index; the check runs where the engine does, so a worker that does not run the engine is not covered; and none of it ran against a real Substrate actor or Microsandbox VM. Hermetic evidence is under [Tests](#tests).

### Token renewal

The token a harness can read lives five minutes (`Gateway::token_ttl`, `RENEWED_TTL`), not the hour a turn's token used to. While the turn runs:

- A renewing thread signs a new token every half of that, with a fresh `iat`, `exp` and `jti` and the same claims, and replaces `~/.branchyard/gateway-token` by rename (0600). Anvil's CLIs and SDKs read `ANVIL_GATEWAY_TOKEN_FILE` on every call ([contract](anvil-contract-v2.md#6-token-renewal-a-sidecar-that-holds-the-token), form A), so a call after a renewal uses the new token with no change to the harness.
- The [effect-ledger proxy](effects.md#begun-before-the-call), which the harness's `ANVIL_GATEWAY_URL` names, calls the gateway with the live token. A call that presents a token this turn issued (the file's, or one it read long ago) or none is made with the live one. A call that presents any other token is refused `401` if effectful, and passes as it is otherwise, for the gateway to refuse. So a harness that cached a token, or a turn that outlives `MAX_TTL`, keeps working.
- The thread stops when the turn ends, before the file is removed, and the last token lapses within five minutes.

The model gateway no longer shares this token on a renewing turn: it signs its own, with an empty grant, for the hour at most. A turn that runs without the proxy (`effects_proxy = false`, or a sandbox with no `effects_sandbox_host`) keeps the one long token in the file, as before, and says so in the same warning as before; renewal needs the proxy to be the one that holds the live token. This is the **host** arrangement, and it stays for every provider that cannot run a proxy in its sandbox; [below](#the-credential-proxy-in-the-sandbox) is the other one, where the harness holds no token and no token file.

### The credential proxy in the sandbox

With the host arrangement the harness can read a five-minute token from a file in its home. With `connectors.sandbox_server` set on a server ([configuration](server.md#connectors)), a sandbox whose provider can run a proxy gets one **inside it**, and the harness is given only `ANVIL_GATEWAY_URL=http://127.0.0.1:18900/mcp`: no `ANVIL_GATEWAY_TOKEN_FILE`, no `~/.branchyard/gateway-token`, and no token in its environment. The proxy ([`by credential-proxy`](surfaces.md#added-with-the-credential-proxy-in-the-sandbox), `sandbox_proxy.rs`):

- listens on the sandbox's loopback and forwards each call to the gateway as the sandbox reaches it (`sandbox_gateway`), with the live token in place of any `Authorization` or `X-Api-Key` the harness sent;
- fetches the token from the server, `POST /v1/turns/token` with `{manifest, branch, turn}` ([the route](server.md#turn-tokens-for-sandboxes)), and renews it at half its life, so a turn longer than an hour keeps working and a copy that leaks dies within five minutes;
- proves the turn with its **per-turn secret**, always (`X-Branchyard-Turn-Secret`), and, where the server lists `connectors.sandbox_identities`, **also** with its **workload identity**: a Google-signed ID token for the server's audience that it reads from the metadata server (`.../instance/service-accounts/default/identity?audience=...`), of a listed service account. The manifest digest, the branch, the turn number and the service account are not secret (the digest is on the console's session view, in the `provisioned` event and in the token's `by_manifest`, and the Workload Identity service account is normally shared by every sandbox), so none of them is enough alone: a harness in sandbox A that mints its pod's ID token still cannot fetch a token for another person's turn B, whose secret it does not hold. The server refuses a request with no secret `auth_required`, with an identity and no secret `auth_required`, and with only the secret where it lists identities `auth_required`. It issues a token only for a turn that is running, admitted with that manifest, with the claims of the turn's recorded grant ([`issue.rs`](../crates/branchyard/src/connectors/issue.rs)), and never anything the request says.

Which provider runs it, and where, is one declaration per provider (`ProviderKind::credential_site`, `providers/`), joined with the operator's choice (`connectors/credential.rs`):

| Provider | Site | Where the proxy runs | Proves the turn with |
|---|---|---|---|
| local process, container, recipe machine | host | the host's [proxy](#token-renewal), as before | the host holds the token |
| Microsandbox | guest | a process the engine starts in the guest before the harness: `by credential-proxy` from `connectors.sandbox_by` (default `by` on the guest's `PATH`), waited for until it prints `listening ADDR`, killed with the turn | the per-turn secret, in `BRANCHYARD_CREDENTIAL_SECRET` of that process only (never an argument or a file) |
| GKE Agent Sandbox | sidecar | a container beside the harness in the pod (`credential-proxy`, image `connectors.sandbox_proxy_image` or the sandbox's own, home mounted read-only), waiting for `.branchyard/credential-proxy.json` ([the pod](agent-sandbox-gke.md#credential-proxy-sidecar)) | the per-turn secret, read from that settings file, and the pod's Workload Identity |
| Substrate | sidecar | the actor's template runs `by credential-proxy --config ~/.branchyard/credential-proxy.json --wait`. Configuration only: no template does yet | the per-turn secret from that file, and the actor's identity |

Without `sandbox_server` every provider keeps the host arrangement, so nothing changes for a deployment that does not set it.

What the arrangement changes, and what it does not:

- The token file and its environment variable are not set, and `shared_token` is none: the [model gateway](model-gateway.md) signs a token of its own, as on a renewing turn.
- The record keeps the **hash** of the turn's secret, with its turn and manifest digest (`Record::credential`), until the turn ends. A guest's secret is in the guest's process environment only. **A sidecar's secret is in its settings file**, `~/.branchyard/credential-proxy.json` (0600) in the home the engine copies into the pod for the turn, because the sidecar is started by the pod's definition, not by the engine, and has no other channel for a value that exists only per turn. The file is removed from the host's home when the turn ends (`Prepared::retire`, before a sandbox is paused), the pod and its copy are destroyed with the allocation, and the record's hash stops admitting the secret at the same moment: a fetch with it is refused once the turn is over. The trade-off, said plainly: the harness in the same pod can read its **own** turn's secret from that file, which is no worse than before, since it could already mint its own turn's ID token at the metadata server and fetch its own turn's token; what it can no longer do is fetch a token for any **other** turn, because it holds no other turn's secret. A guest's harness cannot read its proxy's environment (a separate process), so the Microsandbox arrangement leaks nothing even of its own turn.
- The sandbox's network policy is given the gateway and the server (`Prepared::reach`), as it is given the gateway today.
- **The host's effect-ledger proxy steps aside** for a turn whose sandbox holds the credentials, and the turn says so in a warning: its effects reach the ledger from the gateway's audit log, after the fact, and are not approved first. Moving the ledger into the sandbox is not built.
- A harness in the same sandbox as its proxy can still ask the proxy to call the gateway, and in a pod it shares the network with the sidecar, so it can reach the metadata server too (the sidecar's policy opens it) and read the sidecar's settings file. The token it could obtain that way is the turn's own, bound to its manifest and refused when the turn ends; what it cannot do is keep one past five minutes, read one from a file, or obtain another turn's.

### Each turn

Before a granted turn starts, and before its sandbox exists ([provisioning](provisioning.md#connectors)):

1. Every granted connector must be one the gateway serves, or the turn fails naming it (`connector slack is not served by the gateway (it serves: github)`). A root with `air.yaml` or `air.json` is a single bundle named after its directory. Otherwise Branchyard looks up to four levels below it, skipping hidden directories, `node_modules`, `target` and `dist`. Keep shared bundles within those limits even when Anvil discovers more. Paths such as `team/orders` and `team_orders` produce the same connector ID. Give them distinct names before starting a turn.
2. Branchyard caches each package in `.branchyard/connectors/cache/<id>@<hash>/`. On a miss it runs `anvil package harness <bundle> --out <dir> --workspace <root> --connector <id>`. Anvil embeds the connector ID in the CLI name and SDK defaults, so two connectors with identical bundle files still need separate packages. The BLAKE3 source hash skips `.branchyard/` and `.anvil/` only at the bundle root. With `bundles = "."`, database writes and package caching leave the admitted hash unchanged. Nested directories with those names still count.
3. With two or more granted connectors, `anvil connectors compose --out <staged>/_compose --skills-root <staged> --workspace <root> <bundle...>` writes the composite beside the packages. If it fails (an Anvil without `connectors compose`, for example), nothing of it is placed, the turn records a warning, and the connectors are provided one by one.
4. The packages and `anvil connectors index --grants <file> --out INDEX.md --workspace <root> <bundle...>`'s index (`--workspace` makes Anvil name each bundle by its fleet id, so a nested `team/github` is indexed as `team_github`, as it is granted) replace `~/.branchyard/connectors/` in the private home. Only granted connectors are there.
5. The token is written to `~/.branchyard/gateway-token` (0600), renewed while the turn runs ([token renewal](#token-renewal)), and removed when the turn ends. For a sandbox that runs its own [credential proxy](#the-credential-proxy-in-the-sandbox) nothing is written: the harness holds no token.
6. The harness gets `ANVIL_GATEWAY_URL` and `ANVIL_GATEWAY_TOKEN_FILE` (its home's path as it sees it, `/branchyard/home/...` in a Microsandbox guest), and the one tools line every turn gets (*Your tools: read …/.branchyard/tools/INDEX.md. Find one with `…/bin/tools search WORDS` before you open a skill.*; in a Microsandbox, container or GKE guest the path is `/tools`, where the tree is also exposed and `BRANCHYARD_TOOLS` points). The tool tree's `INDEX.md` lists each granted connector (`- github: …`, from its package's `SKILL.md` description), `_compose` when written, and the rules the connectors line used to carry: never ask for or use upstream credentials, and name a decision you might repeat with `_meta.decision_key` or `X-Branchyard-Decision-Key`. `tools search` finds a connector's operations; see [the tool tree](knowledge-skills.md#the-tool-tree-and-tools-search).
7. The `provisioned` event lists the connectors, the variable names (the two above and `BRANCHYARD_MANIFEST`), the files and the manifest's digest; never the token.
8. `ANVIL_GATEWAY_URL` is the turn's **effect-ledger proxy**, on loopback, in front of the gateway: it decides each effectful call's approval and writes it to the ledger before forwarding it, with the entry's id as the idempotency key; everything else passes through as it is. The token's audience stays the gateway's URL. `[connectors] effects_proxy = false` turns it off; a sandboxed turn needs `effects_sandbox_host` (and `effects_listen`) to reach it, or calls the gateway directly and says so. See [effects](effects.md#begun-before-the-call).

Packaging is behind the `Packager` trait ([`packager.rs`](../crates/branchyard/src/connectors/packager.rs)); `AnvilPackager` runs Anvil's command, and the tests use fakes.

### Configuration

`branchyard.toml` (or the user file):

```toml
[connectors]
gateway = "http://127.0.0.1:8931/mcp"     # a pin: the gateway's /mcp URL, tokens' audience; without it, the registered gateway
bundles = "../connectors"                  # the bundle root (default: connectors/ at the repository root)
anvil = "node /opt/anvil/packages/cli/dist/bin-anvil.js"   # default: anvil
grants = ["github:read"]                   # for new isolated or sandboxed branches that name none
# sandbox_gateway = "http://192.168.127.1:8931/mcp"   # the gateway as a sandbox reaches it
# effects_sandbox_host = "192.168.127.1"   # this host as a sandbox reaches it: the ledger proxy, the delegation endpoint
# effects_listen = "0.0.0.0"               # what those bind (default 127.0.0.1)
# listen = "0.0.0.0"                       # what by gateway start binds, when not the URL's loopback host
# vault_key = "~/.config/branchyard/vault.key"        # default .branchyard/gateway/vault.key, made 0600
```

`gateway` is optional. Without it, `by gateway start` picks a free loopback port and registers the gateway in the repository's [service registry](registry.md#the-connector-gateway); every consumer (`by connect`, `by gateway status`, a turn's `ANVIL_GATEWAY_URL`) finds the live gateway registered with this yard's issuer. A configured `gateway` is an explicit pin and always wins. With neither, connectors are off.

A server's configuration file takes `"connectors": {"gateway", "bundles", "anvil": [...], "issuer", "signing_key", "audit_file", "sandbox_gateway", "run_gateway", "listen", "vault_key"}`; see [server](server.md#connectors). A request that names connectors on a server without them is refused `403 connectors_not_configured`.

### Running the gateway

Anvil in production mode requires an execution record exporter when a bundle includes approved mutations. This applies even if a branch gets only read access. For local checks, `ANVIL_OTEL_EXPORTER=stdout by gateway start` writes the records to the gateway log. For deployments, configure an exporter such as `otlp` on the gateway process and set its destination.

`by gateway start` runs `anvil serve mcp <bundles> --fleet --http <port>` with `ANVIL_INBOUND_AUTH_MODE=branchyard`, the yard's issuer, the gateway URL as audience, `ANVIL_INBOUND_JWKS_URI=file://…/.branchyard/gateway/jwks.json`, `ANVIL_AUDIT_FILE=.branchyard/gateway/audit.jsonl`, `ANVIL_VAULT_KEY_FILE` (made if missing: 32 random bytes, 64 hex characters, 0600) and `ANVIL_VAULT_DIR=.branchyard/gateway/vault`. It starts a supervisor in the background, in its own process group, which restarts the gateway when it exits (backing off up to 30 seconds), reads its audit log every half second, and records itself in `.branchyard/gateway/gateway.json` (pid and start time, so a reused pid is never mistaken for it); output goes to `.branchyard/gateway/gateway.log`. `--foreground` runs the supervisor in the terminal. `by gateway status [--json]` says whether it runs and listens, what it serves and which keys sign; `by gateway stop` ends the process group. Other variables, such as `ANVIL_ALLOWED_HOSTS` and `ANVIL_CONNECT_<CONNECTOR>_CLIENT_ID`, pass through from `by`'s environment.

The supervisor registers the gateway as a `connector_gateway` service: its URL, the yard's issuer, the connectors it serves, `sandbox_url`, its health (`starting` until it listens), and the Anvil process to reclaim (with the supervisor's process group when started in the background). If the supervisor is killed without stopping its gateway, the next `by` in the repository, or `by services gc`, stops the leaked gateway. When something this repository did not start already holds a pinned URL's port, `by gateway start` asks it what it is: an MCP `initialize` with no token, which an MCP server answers with its initialize result (in JSON or as an event stream) or refuses for want of a token (a `401` with a `WWW-Authenticate` challenge, or a `401` or `403` carrying a JSON-RPC error). A gateway is adopted instead of started: it is registered for ten minutes, owned by no process, with nothing to reclaim. Anything else is refused, with what it answered: `port 8931 is held by something that is not a Branchyard gateway: it answered 404 to an MCP initialize`, then `Next:` free the port or pin another URL. A listener that accepts and never speaks is given five seconds. The probe tells an MCP server from something that is not one; it cannot tell Anvil from another MCP server. `by gateway status --json` says where the URL came from (`source`: `pinned` or `registry`). See [registry](registry.md).

A server with `"run_gateway": true` supervises one the same way beside `by serve`, stopped with it; without it, the server only signs tokens and reads the audit log of a gateway someone else runs.

`by connect <connector> [--account NAME] [--api-key-stdin] [--open]` mints your connect token (ten minutes, an empty grant, `by_purpose: "connect"`), and runs `anvil connect <bundles> <connector>` with it in a 0600 file (removed afterwards): Anvil asks the gateway for an authorization URL and prints or opens it, or submits a key read from stdin. The link goes to you; a harness never sees it.

### Audit

The gateway's audit log is read from where the last read stopped (`.branchyard/gateway/audit.cursor`, keyed by the file's identity, so a replaced or truncated log is read from its start; one reader at a time under a lock). Each complete line whose `by_branch` names a branch of this yard is recorded on it as a `connector_call` event, with the line's own time: connector, operation, decision, account, `by_turn`, `sub`, Anvil's `error_code` (as `reason`) and `rule`, the grant entry, upstream status, latency and `input_sha256`. Lines for other branches and yards are skipped. The log is read while a granted turn runs (every 250 ms, and once more when it ends), by the gateway supervisor, by `by log` (and `--follow`) and `by watch` before they read, and by a server's poller. `by log` prints `connector: github github.issues.create denied (policy_denied, 0 ms)`; `by log --json` gives `{"activity": "connector_call", "connector_call": {...}}`; `by watch` shows the latest call as what the branch is doing.

A crash between recording a line and moving the cursor records that one line again on the next read.

Each line also feeds the [effect ledger](effects.md#the-audit-log-as-a-second-source): one naming an entry's idempotency key settles an `unknown` entry, and one that says its effect class without a ledger entry is recorded as a call that went around the proxy (once, however often it is read).

### Sandboxes

A sandboxed harness cannot reach the host's loopback, so a sandboxed branch with a grant gets `[connectors] sandbox_gateway` (server: `connectors.sandbox_gateway`) as `ANVIL_GATEWAY_URL`, and fails its turn naming that setting when there is none. The token's audience stays the gateway's canonical URL, which is what Anvil checks.

- **Microsandbox**: point `sandbox_gateway` at an address of the host the guest routes to, and have the gateway listen there (`listen = "0.0.0.0"` or that address). Anvil requires HTTPS for a non-loopback audience but not for the address a client dials, so the audience can stay `http://127.0.0.1:...`. Not checked on a KVM host.
- **Substrate**: point `sandbox_gateway` at a URL the actor's egress reaches, such as the gateway exposed through the cluster's routed ingress. Not checked against a cluster.

`effects_sandbox_host` and `effects_listen` are this host as a sandbox reaches it: what a per-turn service for a sandboxed harness binds (`effects_listen`, default `127.0.0.1`) and the host the harness dials (`effects_sandbox_host`). The effect-ledger proxy and a sandboxed turn's [delegation endpoint](delegation.md#sandboxed-harnesses) both use them, so one address serves both; `by` reads them whether or not a gateway is configured (a server, from `connectors`, only with one). `sandbox_gateway` stays separate because the gateway need not run on this host.

The target rule is that **a sandboxed branch may reach only the gateway**. It is **not enforced** in a sandbox: Microsandbox guests get the runtime's default network, and Substrate's egress policy is not vendored, so a branch's [network policy](egress.md) is not applied there. Until it is, a sandboxed harness can reach whatever its network allows; it still holds no upstream credential, and the gateway still enforces its grant.

### Egress

A local branch can be held to the gateway: `--network none --connector github:read` runs its harness under an [egress policy](egress.md) that allows nothing but the gateway. A turn with a grant adds the host and port of the gateway URL it is given to its policy's rules, for that turn only; the branch's stored policy stays as set. That URL is the turn's effect-ledger proxy, so a confined harness reaches the gateway only through the ledger. On Linux where unprivileged namespaces are allowed, the harness's only network is then the egress proxy, so the gateway is all it reaches. The packaged SDKs reach the gateway through `HTTPS_PROXY` and `HTTP_PROXY`, which the turn sets, with `NO_PROXY` empty so a gateway on loopback goes through the proxy too.

### Delegation, rigs and the server

See [delegation](delegation.md#connectors), [rigs](rigs.md) and [server](server.md#connectors). A third-party surface gives and inspects grants through the [SDK](sdk.md#connectors): the grant it gives a conversation's branch is the ceiling of everything that branch delegates.

A child spawned on another harness gets its narrowed grant the same way on every harness: the files above in its private home, the two variables on its process, and the instruction line through that harness's own channel (Claude Code's appended system prompt, Codex's `developerInstructions`, an ACP agent's first-prompt preamble, Antigravity's `GEMINI.md`). [Children on other harnesses](delegation.md#children-on-other-harnesses) has the table, profile by profile, with the delegation server beside it and the test that covers each.

## Anvil side

Built in Anvil (ADR-0029 there, `docs/branchyard.md`): the `branchyard` inbound mode, grant checks in `execute()` before any upstream call, the vault and connect flow, the audit log, gateway mode in the generated CLI and the Python and TypeScript SDKs, `anvil package harness` and `anvil connectors index`, and the `examples/github-mini` fixture both repositories test against. Where Anvil's implementation refines the contract, Branchyard matches it:

- Every tool is on the wire as `<connector>__<tool>`, even when the gateway serves one bundle; the packaged SDKs and CLI handle that, the harness never sees it.
- Grant globs match the AIR operation id with or without its service prefix (`issues.*` and `github.issues.*` both match `github.issues.list`), `?` matches one character, and the first entry that allows a call picks its account.
- `by_grants` is required in every token (an empty list is allowed); a token whose `exp` is more than an hour (plus leeway) ahead is refused, and a connect token whose `exp` is more than ten minutes after its `iat`. `by_tenant`, `by_branch` and `by_turn` are strings of at most 256 characters.
- Connector ids are `[A-Za-z0-9_-]{1,64}` (fleet prefixes), and `confirm` may only be `"allow"`.
- The connect routes are `/connect/start`, `/connect/callback`, `/connect/api-key` and `/connect/status`; `anvil connect <workspace> <connector>` takes `--gateway`/`ANVIL_GATEWAY_URL`, `--token-file`/`ANVIL_GATEWAY_TOKEN_FILE` and `--api-key-stdin`, and every connect route but the callback needs the person's connect token (`by_purpose: "connect"`), never a turn's token.
- An SDK built with `anvil compile` rather than packaged may need `ANVIL_GATEWAY_CONNECTOR`; packaged ones (what Branchyard places) do not.
- The vault needs `ANVIL_VAULT_KEY_FILE` (0600) and takes `ANVIL_VAULT_DIR`.
- A package holds `SKILL.md`, `reference/`, `schemas/`, `examples/`, `python/`, `typescript/`, `bin/<connector>` (a Node.js 18+ script) and `harness.json` with the bundle hash. Branchyard keys the cache by connector ID and its own BLAKE3 bundle hash.
- Audit lines carry `input_sha256` (not `input_hash`), `error_code`, `rule`, `dry_run` and `trace_id` besides the contract's fields.

## Tests

- Unit: grant parsing, both wire forms (the object and the flag string, a bad mode refused with the parser's words), globs, intersection and narrowing chains (`branchyard-provision`, 7); a `SpawnSpec` whose `connectors` mix the two forms (`branchyard`); key rings, rotation, signing and verification, bad key files, bundle discovery and hashing, audit line and time parsing, the gateway command, vault key and supervisor restarts (`branchyard`, 10); `[connectors]` parsing and rendering (`branchyard-setup`); `--connector`, `by gateway`, `by connect`, default grants and rig seats (`by`); the server's configuration file.
- Manifest and renewal (hermetic: fakes only, no model): `manifest.rs` (the digest over sorted compact JSON; only a change of tools is one; the file holds no token), `connectors/renewal.rs` (a minted token's window and claims; the live token remembers what it issued; the renewer replaces the file and stops when dropped, with a one-second token); `crates/branchyard/tests/connectors.rs` (`a_session_runs_every_turn_on_one_manifest_until_its_tools_change`: file, environment variable, `by_manifest`, the `provisioned` event, a send with the same tools, a newer policy version, new tools); `crates/branchyard/tests/effects.rs` (`a_turn_longer_than_its_token_keeps_calling_the_gateway_on_renewed_tokens`: a two-second token, a harness that waits on a named pipe until its first token has lapsed and then calls with the stale token, with none and with the file's, a mock gateway that sees only live, signed tokens naming the manifest, the file changed, and no file after the turn).
- Bundle digests and resume (hermetic: fake packager, fake provider, the fake ACP agent): `bundles.rs` (the digests a manifest records for a chosen skill and its needs; a skill, a store entry and a served bundle that differ name both digests; a manifest without a digest checks nothing), `connectors/packager.rs` (a directory is hashed once until a file changes), and in `crates/branchyard/tests/connectors.rs`: `a_host_that_serves_another_bundle_than_the_admitted_one_fails_the_turn_before_the_harness`, `a_store_package_whose_files_changed_is_not_linked_into_the_turn`, `a_skill_this_host_holds_in_other_files_fails_the_turn_naming_both_digests` and `a_resumed_sandbox_gets_a_fresh_manifest_a_new_token_and_loses_what_was_deselected` (the fake provider looks for the token file at each pause).
- Credential proxy in the sandbox (hermetic: mock HTTP servers on loopback, the fake sandbox provider, a stand-in `by`; no model, no cloud): `connectors/sandbox_proxy/tests.rs` (calls carry the turn's token and never the harness's, the fetch proves the turn with its secret on its own header, the token is renewed before it expires, a refused fetch is said at start and on a call, a workload identity reads the metadata server's ID token and sends it as the bearer, a stopped proxy stops fetching, a sidecar follows its settings file from turn to turn and serves nothing while it is gone); `connectors/issue.rs` and `crates/branchyard/tests/connectors.rs` (`a_running_turn_is_issued_a_five_minute_token_from_its_recorded_grant_and_a_finished_one_is_not`: wrong manifest, wrong turn, another tenant's account, a secret nobody recorded, then a token for the running turn that verifies with the recorded grant and `exp - iat = 300`, then refused once the turn has finished; `a_microsandbox_guest_runs_its_own_credential_proxy_and_the_harness_holds_no_token`: the guest's `by` started with the turn's coordinates and the secret in its environment only, the harness given a loopback URL with no token file, no file in its home and no secret in its environment, the record holding only the hash, the secret refused after the turn and the process gone); `providers/tests.rs` (each provider's site, and the harness environment, files and settings per provider with and without `sandbox_server`); `connectors/guest/tests.rs`; `crates/branchyard-agent-sandbox/src/tests.rs` (the pod spec has the `credential-proxy` container with the home read-only, the policy opens the metadata server only then, a stranger in the pod fails verification); `crates/branchyard-cli/tests/credential_proxy.rs` (the built `by credential-proxy`: flags, a sidecar waiting for its settings file, a refused token ending it with the server's reason); `crates/branchyard-server/tests/turn_token.rs` (the route with Google-signed ID tokens against a mock of Google's keys: with identities listed, an allow-listed identity without the turn's secret, with a guessed secret and with another running turn's secret are all refused, as is the secret alone; then unknown service account, wrong audience, wrong manifest, wrong turn, other tenant, unknown branch, a body carrying claims, then identity plus secret gets a token, then a finished turn is refused; with none listed, the secret alone is admitted and a Google token alone is not).
- Engine (`crates/branchyard/tests/connectors.rs`, 15, fake packager and the fake ACP agent): a granted turn sees its packages, index, URL and a 0600 token that verifies against the yard's JWKS with the contract's claims, no `by_purpose`, and an `exp` within the turn's deadline; a connect token carries `by_purpose: "connect"`, no grant, branch or turn, and lives at most ten minutes; a second turn reuses the cached package and gets a new token; the token appears in neither the event log nor the stored record, and the index is in the instructions; no grant, no token; an unserved connector, a missing gateway and a missing private home each refused by name; children narrowed by spawn, by seat and on a send; audit lines recorded once, a partial line kept for later, a rotated log read again; a sandboxed turn given the sandbox address or failed naming it; a granted, delegated Antigravity turn (a shell in its place) given its packages, the variables, the connectors' line and the skill in `GEMINI.md`, the delegation server in its `mcp_config.json` and its policy as permission rules; and the fake agent as `deepseek-harness-acp`, a profile with no provisioner, given the variables, a token file and the delegation server.
- CLI (`crates/branchyard-cli/tests/connectors.rs`, 2): `by gateway start|status|rotate-key|jwks|stop` supervising a stand-in Anvil written in Python, a granted turn calling it through its token, `by log` and `by log --json` showing the two calls, `by connect` (with a connect token), and a refusal without a private home.
- HTTP client (`crates/branchyard-cli/tests/sdk_client.rs`, running `tests/sdk_client_e2e.py` against `by serve` with the fake agent and a fake Anvil): a surface's conversation created with a grant, its harness spawning a child that asks for more and gets the intersection, visible in `inspect().grants` on both sides; a send that names no grant keeping it; a child asking for a connector its parent lacks refused `denied`; a grant without a private home refused before a branch exists. `tests/test_sdk_client.py` covers the client's grant round trips and the grant's private home against a scripted server ([SDKs](sdk.md#connectors)).
- Server (`crates/branchyard-server/tests/connectors.rs`, 2): the JWKS route, refusal without a gateway, the principal and `<repo>/<branch>` in a verified token, and audit lines recorded by the poller for that repository only.
- **Against Anvil** (`crates/branchyard-cli/tests/anvil_e2e.rs`, ignored by default; it skips with a message without `node`, `python3` and a built Anvil at `ANVIL_BIN` or `/home/user/anvil/packages/cli/dist/bin-anvil.js`): compiles `examples/github-mini` against its mock upstream, `by gateway start`, `by connect github --api-key-stdin`, then a branch granted `github:read` runs the fake ACP agent, whose turn runs the packaged Python SDK in gateway mode: listing issues returns the mock's two, creating one is refused `policy_denied` (`policy/grant_denied`), and `by log --json` shows two `connector_call` events; the turn's own token is refused `403` at the gateway's `/connect/api-key`. Run it with `cargo test -p branchyard-cli --test anvil_e2e -- --ignored`.

## What is not done

- The manifest's bundle digests are [enforced by the engine](#the-turn-manifest) on each host, not by Anvil. The credential proxy in the sandbox and the server's token fetch are built ([above](#the-credential-proxy-in-the-sandbox)) and tested hermetically, not run on a real GKE cluster, GCE VM or Microsandbox guest: the GCE metadata server, Workload Identity and a pod's sidecar have not been exercised, the effect ledger does not move into the sandbox, and a Substrate template does not run the sidecar. Where `sandbox_server` is unset, or the provider cannot run a proxy, the proxy that renews still runs on the host that runs the turn and the token file is still in the harness's home. A sandbox-held turn sets Anvil's `ANVIL_GATEWAY_AUTH=proxy` (contract item 6, option C, built in Anvil), so Anvil's clients send no token and read no file; no test runs a real Anvil client behind the proxy.
- Effects, approvals and undo are Branchyard's side only until Anvil declares effects; see [effects](effects.md#what-is-not-done).
- Egress enforcement for sandboxes (above), and any check of the sandbox addresses on a KVM host or a Substrate cluster.
- A real harness using a connector: the end-to-end test drives the packaged SDK from the fake agent's shell.
- A real sign-in from the console: its connect calls are tested against a mock of the gateway's connect routes, shaped after Anvil's `serve-fleet-http.ts` (hermetic), not against a running gateway or a provider. Disconnecting an account: the gateway route exists now (`POST /connect/disconnect`, [Anvil contract v2, item 2](anvil-contract-v2.md#2-disconnect), built in Anvil's PR #91, hermetic, no upstream revocation), and the console does not call it yet.
- Codex's shell commands and `ANVIL_GATEWAY_TOKEN_FILE`: Codex drops variables named like `*TOKEN*` from the environment of the commands it runs by default ([delegation](delegation.md#what-a-delegated-harness-gets)), so a Codex harness on a granted branch would have the variable and its packaged CLI would not. Not tested and not changed; Codex's `shell_environment_policy.set` could name it.
- The gateway as an MCP server of the harness's own, for a harness without a shell ([above](#files-in-the-harness-home-anvil-packages-branchyard-places)): every harness Branchyard drives reaches it through its shell.
- One gateway per host for several local repositories: each local yard runs its own (`by gateway` per repository) with its own issuer and keys.
- Removing a branch removes its home, and with it the placed packages; nothing else is tracked in `provisioned.json` for connectors, since the token file is removed when each turn ends.

## Catalog

[`catalog/connectors.toml`](../catalog/connectors.toml) is the starting list of connectors Anvil adopts from: 55 servers, generated from emdash's MCP catalog (`apps/emdash-desktop/src/core/primitives/mcp/api/catalog.ts`, Apache-2.0, pinned under `vendor/emdash/`). `by connectors catalog [--json]` prints it, followed by what `by catalog refresh` last read from the official MCP registry (`"live": true` in JSON), each pinned at its version and matched to a baseline entry with the same URL or package (`same_as`). The live part is cached with checksums and refused when they do not verify; see [live catalogs](registry.md#live-catalogs). Listing a connector grants nothing: a branch reaches one only through a grant and the gateway above.

Each entry has:

| Field | Meaning |
|---|---|
| `id`, `name`, `description` | emdash's key (with `_` as `-`), name and description |
| `kind` | `remote-mcp`: a Streamable HTTP MCP server at `url` (46 entries); `stdio-package`: a package run over stdio, with its `command`, `args` and `package` (such as `npx -y resend-mcp`; 7); `stdio-command`: a CLI's own MCP mode (`gt mcp`, `executor mcp`; 2) |
| `auth` | `server`: the remote server runs its own authorization, as the MCP authorization specification describes (usually OAuth), which the gateway's connect flow completes; `header`: a credential in an HTTP header; `env`: a credential in a variable; `none` |
| `credentials` | The header or variable names a credential goes in, each `required` or optional; never a value (emdash's placeholders are dropped) |
| `homepage` | The server's documentation |
| `source` | `emdash:<key>`, the entry it came from |

Nothing in emdash's catalog is a plain API yet; an OpenAPI or GraphQL contract Anvil compiles directly needs no catalog entry. To adopt one, Anvil reads the entry's URL or package as an MCP source (its ADR-0016) and produces the reviewed model; the catalog is not consulted at run time. The file is regenerated from the vendored source by `BRANCHYARD_BLESS=1 cargo test -p branchyard-controls catalog`, and that test fails when the checked-in file differs from what the pinned source gives, so a re-pin of emdash shows every added, removed or changed server as a diff to review.
