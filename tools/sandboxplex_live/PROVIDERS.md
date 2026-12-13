# Check standalone Microsandbox and Agent Substrate workers

[Branchyard admission](../../crates/branchyard/src/provider_admission.rs)
allows SandboxPlex reservations only for the managed gVisor container and
Kubernetes Agent Sandbox profiles. These two additional checks use the real
[Microsandbox](../../crates/branchyard-microsandbox/tests/microsandbox.rs)
and [Substrate](../../crates/branchyard-substrate/tests/cluster.rs) Rust
integration tests. They exercise the adapters directly with deterministic
guest commands. Each record says `managed: false`. Neither can qualify
AIPlex admission, enforcement of managed deadlines or capacity return.

Use an exclusive disposable host with no outbound Internet access, no model
credentials and a trusted Branchyard checkout. Run from its root in Bash.
Use Python 3.11+, the pinned Rust toolchain and an already populated Cargo
cache. Keep all receipts outside the build directory. Each invocation needs
a new output path. A failed check exits nonzero.

## Prepare the selected test binary

Use a separate build directory for each worker. The Microsandbox tests
compile the host workspace path into the executable and reuse fixed names.
Build and run on the same host. Do not share this target directory.

```bash
set -euo pipefail
umask 077
export TMPDIR=/tmp
export CARGO_TARGET_DIR="$(mktemp -d /tmp/by-target.XXXXXXXX)"
mkdir -p "$CARGO_TARGET_DIR/tmp"
evidence="$(mktemp -d "$PWD/provider-evidence.XXXXXXXX")"
runner=tools/sandboxplex_live/providers.py

build_provider_test() {
  cargo test --locked --offline --no-run --message-format=json-render-diagnostics "$@" |
    python3 -c 'import sys,json
rows = (json.loads(line) for line in sys.stdin)
[path] = [r["executable"] for r in rows if r.get("executable") and r["target"]["kind"] == ["test"]]
print(path)'
}
```

Use the section for the selected provider. The first invocation lists the
ignored tests and checks prerequisites. A `ready` result launches no guest.
Only the second invocation runs tests. To inventory missing host inputs
before building, omit `--test-binary` and expect a failed preflight record.

## Microsandbox on Linux x86_64

Provide read/write KVM access, libcap-ng development files and the
[reviewed patched runtime](../../docs/microsandbox-runtime.md). Set
`MSB_PATH` and `MSB_LIBKRUNFW_PATH` from its trusted environment file.
Keep the host offline throughout. The provider uses its default network.
Use an approved, locally cached Alpine image with `sh`, `sleep`, `cat`,
`printf`, `awk` and `nproc`. Set `ALPINE_PIN` to the complete approved
`repository@sha256:…` reference. The export below needs only the local
Docker daemon. An already approved Docker save tar and its expected
SHA-256 can replace the export.

```bash
msb_test=$(build_provider_test -p branchyard-microsandbox --features microsandbox --test microsandbox)
: "${MSB_PATH:?}" "${MSB_LIBKRUNFW_PATH:?}" "${ALPINE_PIN:?}"
[[ $ALPINE_PIN =~ ^[^@]+@sha256:[a-f0-9]{64}$ ]]
image_id=$(docker --host unix:///var/run/docker.sock image inspect --format '{{.Id}}' "$ALPINE_PIN")
archive="$CARGO_TARGET_DIR/alpine.tar"
docker --host unix:///var/run/docker.sock image save -o "$archive" "$image_id"
printf '%s\n' "$ALPINE_PIN" > "$evidence/alpine-pin.txt"
hash=$(sha256sum "$archive" | cut -d ' ' -f 1)
msb_args=(microsandbox --test-binary "$msb_test" --image-tar "$archive" --image-sha256 "$hash")
python3 "$runner" "${msb_args[@]}" --out "$evidence/msb-ready.json"
python3 "$runner" "${msb_args[@]}" --run-disposable --out "$evidence/msb.json"
```

The runner checks the repository build plan, executable and firmware against
local provenance. It loads the exact archive into a fresh private `MSB_HOME`.
It checks lifecycle, guest-visible one CPU and at most 512 MiB RAM, private
root writes, descendant termination and resume through a second provider
instance. The final VM inventory must be empty. A rescue removal still
fails the run. Guest-visible limits alone do not demonstrate throttling or
OOM behavior.

## Agent Substrate on an existing disposable local cluster

Use a prepared local lab compatible with the
[vendored Control API](../../vendor/substrate/pkg/proto/ateapipb/ateapi.proto).
Provide `grpcurl` on PATH and Git on the system path. Use dedicated
unauthenticated HTTP loopback forwards to the local Control API and router.
Keep the forwarded ports private to this isolated machine. No cluster,
template, storage service or forwarding session is created by this runner.

Use an empty, exclusive atespace with a single-container gVisor
[bridge template](../../docs/substrate.md), a matching private signing key,
a writable `/workspace`, an approved cached image, local storage and outbound
traffic denied at the worker boundary. Set the two forwards and names below
to those installed in the lab. Supply `BRIDGE_KEY` as an absolute path to a
mode 0600 key and `BRIDGE_PIN` as the full approved image reference.

```bash
cluster_test=$(build_provider_test -p branchyard-substrate --test cluster)
export BY_SUBSTRATE_ENDPOINT=http://127.0.0.1:8080
export BY_SUBSTRATE_ROUTER=http://127.0.0.1:8081
export BY_SUBSTRATE_ATESPACE=by-qual
export BY_SUBSTRATE_TEMPLATE=bridge
export BY_SUBSTRATE_KEY="${BRIDGE_KEY:?}"
export BY_SUBSTRATE_IMAGE="${BRIDGE_PIN:?}"
python3 "$runner" substrate --test-binary "$cluster_test" --out "$evidence/cluster-ready.json"
python3 "$runner" substrate --test-binary "$cluster_test" --run-disposable --out "$evidence/cluster.json"
```

The runner reads the template UID, image and sandbox class from Control,
runs lifecycle and process conformance, superseded credential rejection
and a Git worktree round trip. It rejects a changed template and checks
`ListActors` before and after execution, including on test failure. A
declared sandbox class does not independently attest the worker runtime.
The cluster setup and snapshot tests are excluded.

## Interpret a failure

The JSON records the test binary hash, selected provider, timings and
completed cases. `live: true` requires all selected cases and a verified
empty inventory. No raw service response or guest output enters the JSON.
If a Rust test exits nonzero, inspect the named test and reported source
line on the disposable host. A wrong binary, skipped case or missing feature
fails even when the test process exits zero. On interruption, a nonempty
inventory or an unreadable inventory, inspect the worker and discard the
disposable lab before retrying. The suite never bulk-deletes cluster actors.
Keep the receipts when disposing of the worker and its dedicated build tree.
