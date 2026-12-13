#!/bin/sh
# Run two scripted ACP turns against the installed CLI. No model or provider login.
set -eu

fixture=$(cd "$(dirname "$0")/../tools/sandboxplex_compat" && pwd)/fake-acp-agent
test -r "$fixture"
command -v by >/dev/null
command -v python3 >/dev/null
work=$(mktemp -d)
trap 'rm -rf "$work"' 0
mkdir "$work/home"

# Leave the caller's repo, credentials, server settings and Git configuration alone.
env -i PATH="$PATH" HOME="$work/home" GIT_CONFIG_NOSYSTEM=1 NO_COLOR=1 \
    FIXTURE="$fixture" sh -eu -s "$work" <<'DEMO'
cd "$1"
git init -q -b main demo
cd demo
git config user.name Demo
git config user.email demo@example.invalid
cat > check.sh <<'CHECK'
grep -qx 200 status.txt && grep -qx ok result.txt
CHECK
git add check.sh
git commit -qm "Require HTTP 200 and an ok body"
base=$(git rev-parse HEAD)

# Both profiles launch this script. We choose the status and the fixture writes "ok".
cat > "$1/agent" <<'AGENT'
#!/bin/sh
set -eu
case "$BRANCHYARD_BRANCH" in
    health-gemini-cli) echo 500 > status.txt ;;
    health-qwen-code)  echo 200 > status.txt ;;
    *) exit 1 ;;
esac
exec python3 "$FIXTURE" "$@"
AGENT
chmod +x "$1/agent"

by fan "Make the health check pass" --name health --harness gemini-cli,qwen-code \
    --command "$1/agent" --check "sh check.sh" --yes
by compare --fan health --check
by compare --fan health --diff health-gemini-cli health-qwen-code

if by merge health-gemini-cli; then
    echo "Unexpected merge of the failing candidate" >&2
    exit 1
fi
test "$(git rev-parse HEAD)" = "$base"
echo "The failing candidate left main unchanged."
by merge health-qwen-code
sh check.sh
echo "Verified on main: HTTP $(cat status.txt), body $(cat result.txt)"
DEMO
