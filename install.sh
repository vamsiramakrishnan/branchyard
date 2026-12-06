#!/bin/sh
# Install Branchyard's verified prebuilt binaries and start guided setup.
#   curl -fsSL https://github.com/vamsiramakrishnan/branchyard/releases/latest/download/install.sh | sh -s -- --setup
#   sh install.sh --version 0.2.1 --prefix "$HOME/.local" --no-setup
set -eu

repo=vamsiramakrishnan/branchyard
version=${BRANCHYARD_VERSION:-}
prefix=${BRANCHYARD_PREFIX:-${HOME:-}/.local}
base_url=${BRANCHYARD_INSTALL_BASE:-}
setup=auto
yes=0
dry_run=0
runtime=0
no_modify_path=${INSTALLER_NO_MODIFY_PATH:-0}
verify_attestation=0
completions=0
uninstall=0

fail() { printf 'install.sh: %s\n' "$*" >&2; exit 1; }
usage() {
    cat <<'HELP'
Install Branchyard without a Rust toolchain or a source checkout.

Options:
  --version VERSION     install this release (default: latest stable release)
  --prefix DIR          install into DIR/bin (default: ~/.local)
  --base-url URL        use an HTTPS release mirror or a file:// directory
  --runtime             install the Linux GNU build with Microsandbox support
  --setup               start the guided setup after installation
  --no-setup            install binaries only
  --yes                 take setup defaults without a terminal; creates no cloud resources
  --no-modify-path      do not edit shell profile files to add DIR/bin to PATH
  --verify-attestation  verify SHA256SUMS with gh attestation verify before installing
  --completions         install shell completions (bash/zsh/fish) and manpage into DIR/share
  --uninstall           remove installed Branchyard binaries, completions and manpage from DIR
  --dry-run             show the release and installation path without downloading or writing
  -h, --help            print this help
HELP
}
while [ "$#" -gt 0 ]; do
    case "$1" in
        --version|--prefix|--base-url)
            option=$1; [ "$#" -ge 2 ] || fail "$option needs a value"
            case "$option" in --version) version=$2 ;; --prefix) prefix=$2 ;; --base-url) base_url=$2 ;; esac
            shift 2 ;;
        --version=*) version=${1#*=}; shift ;;
        --prefix=*) prefix=${1#*=}; shift ;;
        --base-url=*) base_url=${1#*=}; shift ;;
        --runtime) runtime=1; shift ;;
        --setup) setup=yes; shift ;;
        --no-setup) setup=no; shift ;;
        --yes) yes=1; shift ;;
        --no-modify-path) no_modify_path=1; shift ;;
        --verify-attestation) verify_attestation=1; shift ;;
        --completions) completions=1; shift ;;
        --uninstall) uninstall=1; shift ;;
        --dry-run) dry_run=1; shift ;;
        -h|--help) usage; exit 0 ;;
        *) fail "unknown option $1; run with --help" ;;
    esac
done
version=${version#v}
case "$version" in *[!0-9A-Za-z.+-]*) fail 'version must be a release version such as 0.0.1' ;; esac
[ -n "$prefix" ] && [ "$prefix" != / ] || fail 'choose a nonempty --prefix directory you own'
case "$prefix" in /*) ;; *) fail '--prefix must be an absolute path' ;; esac
while [ "$prefix" != / ] && [ "${prefix%/}" != "$prefix" ]; do
    prefix=${prefix%/}
done
if [ -n "$base_url" ]; then
    while [ "$base_url" != / ] && [ "$base_url" != 'file:///' ] && [ "${base_url%/}" != "$base_url" ]; do
        base_url=${base_url%/}
    done
fi

removed=0
remove_target() {
    target=$1
    if [ -e "$target" ] || [ -L "$target" ]; then
        if [ "$dry_run" = 1 ]; then
            printf 'would remove %s\n' "$target"
        else
            rm -f "$target"
            printf 'removed %s\n' "$target"
        fi
        removed=$((removed + 1))
    fi
}
if [ "$uninstall" = 1 ]; then
    remove_target "$prefix/bin/by"
    remove_target "$prefix/bin/branchyard-server"
    remove_target "$prefix/bin/branchyard-bridge"
    remove_target "$prefix/share/man/man1/by.1"
    remove_target "$prefix/share/bash-completion/completions/by"
    remove_target "$prefix/share/zsh/site-functions/_by"
    remove_target "$prefix/share/fish/vendor_completions.d/by.fish"
    if [ "$removed" = 0 ]; then
        printf 'Nothing to uninstall in %s\n' "$prefix"
    fi
    exit 0
fi

case "$base_url" in
    http://*) fail "refusing plain http: $base_url" ;;
    https://*|file://*|'') ;;
    *://*) fail '--base-url must use https:// or file://' ;;
    *) base_url="file://$base_url" ;;
esac
if [ -z "$base_url" ]; then
    if [ -n "$version" ]; then base_url="https://github.com/$repo/releases/download/v$version"
    else base_url="https://github.com/$repo/releases/latest/download"; fi
fi

os_name=$(uname -s 2>/dev/null || printf unknown)
arch_name=$(uname -m 2>/dev/null || printf unknown)
case "$arch_name" in
    x86_64|amd64|AMD64) norm_arch=x86_64 ;;
    aarch64|arm64|ARM64) norm_arch=aarch64 ;;
    *) norm_arch=$arch_name ;;
esac
case "$os_name" in
    Darwin)
        resolved_os=macos
        resolved_target="${norm_arch}-apple-darwin"
        ;;
    Linux)
        resolved_os=linux
        if [ "$runtime" = 1 ]; then
            resolved_target="${norm_arch}-unknown-linux-gnu"
        else
            resolved_target="${norm_arch}-unknown-linux-musl"
        fi
        ;;
    *)
        resolved_os=$os_name
        resolved_target="${norm_arch}-${os_name}"
        ;;
esac
if [ "$runtime" = 1 ]; then
    case "$os_name:$norm_arch" in
        Linux:x86_64|Linux:aarch64) ;;
        *) fail "--runtime requires Linux (x86_64 or aarch64); detected $os_name/$arch_name. Omit --runtime for the portable build." ;;
    esac
fi

orig_path=$PATH
brew_shadow_path() {
    existing_by=$(PATH="$orig_path" command -v by 2>/dev/null || true)
    [ -n "$existing_by" ] || return 1
    [ "$existing_by" = "$prefix/bin/by" ] && return 1
    case "$existing_by" in
        /opt/homebrew/*|/usr/local/Cellar/*|/home/linuxbrew/*|*/.linuxbrew/*)
            printf '%s\n' "$existing_by"
            return 0 ;;
    esac
    if PATH="$orig_path" command -v brew >/dev/null 2>&1; then
        brew_prefix=$(PATH="$orig_path" brew --prefix 2>/dev/null || true)
        if [ -n "$brew_prefix" ]; then
            case "$existing_by" in
                "$brew_prefix"/*)
                    printf '%s\n' "$existing_by"
                    return 0 ;;
            esac
        fi
    fi
    return 1
}

if [ "$dry_run" = 1 ]; then
    mode=portable
    [ "$runtime" = 1 ] && mode=runtime
    printf 'target: %s (os: %s, arch: %s)\n' "$resolved_target" "$resolved_os" "$norm_arch"
    printf 'mode: %s\n' "$mode"
    printf 'prefix: %s\n' "$prefix"
    printf 'would install by, branchyard-server and branchyard-bridge from %s into %s/bin\n' "$base_url" "$prefix"
    [ "$completions" = 0 ] || printf 'would install shell completions and manpage into %s/share\n' "$prefix"
    [ "$verify_attestation" = 0 ] || printf 'would verify release attestation against %s with gh\n' "$repo"
    [ "$setup" = no ] || printf 'would continue with guided setup when a terminal is available\n'
    if shadow=$(brew_shadow_path); then
        printf 'note: Homebrew by (%s) is on PATH and may shadow %s/bin/by\n' "$shadow" "$prefix"
    fi
    exit 0
fi

if [ "$verify_attestation" = 1 ]; then
    command -v gh >/dev/null 2>&1 || fail '--verify-attestation requires the GitHub CLI (gh) on PATH'
fi

work=$(mktemp -d "${TMPDIR:-/tmp}/branchyard-install.XXXXXX")
cleanup() {
    rm -rf "$work"
    if [ -d "$prefix/bin" ]; then
        rm -f "$prefix/bin/.by.stage.$$" \
              "$prefix/bin/.branchyard-server.stage.$$" \
              "$prefix/bin/.branchyard-bridge.stage.$$"
    fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
fetch() {
    case "$base_url" in
        file://*) cp "${base_url#file://}/$1" "$work/$1" ;;
        https://*)
            if command -v curl >/dev/null 2>&1; then
                curl --proto '=https' --tlsv1.2 -fsSL "$base_url/$1" -o "$work/$1"
            elif command -v wget >/dev/null 2>&1; then
                wget --https-only -q "$base_url/$1" -O "$work/$1"
            else fail 'install curl or wget, then rerun this command'; fi ;;
    esac || fail "could not download $1 from $base_url; check the release and retry"
}
fetch_optional() {
    case "$base_url" in
        file://*)
            [ -f "${base_url#file://}/$1" ] && cp "${base_url#file://}/$1" "$work/$1" ;;
        https://*)
            if command -v curl >/dev/null 2>&1; then
                curl --proto '=https' --tlsv1.2 -fsSL "$base_url/$1" -o "$work/$1" 2>/dev/null
            elif command -v wget >/dev/null 2>&1; then
                wget --https-only -q "$base_url/$1" -O "$work/$1" 2>/dev/null
            else
                return 1
            fi ;;
        *) return 1 ;;
    esac || { rm -f "$work/$1"; return 1; }
}

# dist owns platform selection and archive checksums.
# Its sha256 implementation expects sha256sum; provide macOS's equivalent locally.
if ! command -v sha256sum >/dev/null 2>&1; then
    command -v shasum >/dev/null 2>&1 || fail 'install sha256sum or shasum to verify downloads'
    mkdir "$work/bin"
    cat > "$work/bin/sha256sum" <<'SHIM'
#!/bin/sh
exec shasum -a 256 "$@"
SHIM
    chmod 0755 "$work/bin/sha256sum"
    PATH="$work/bin:$PATH"; export PATH
fi
case "$base_url" in
    file://*)
        mirror=$(cd "${base_url#file://}" && pwd) || fail 'release mirror directory does not exist'
        base_url="file://$mirror" ;;
esac
packages="branchyard-cli branchyard-server branchyard-bridge"
first=branchyard-cli
if [ "$runtime" = 1 ]; then packages=branchyard-runtime; first=branchyard-runtime; fi
fetch "$first-installer.sh"
release_version=$(sed -n 's/^APP_VERSION="\([0-9A-Za-z.+-]*\)"$/\1/p' "$work/$first-installer.sh")
[ -n "$release_version" ] || fail 'release installer has no version; use a valid Branchyard release'
case "$release_version" in *[!0-9A-Za-z.+-]*) fail 'release installer has an invalid version' ;; esac
if [ -n "$version" ] && [ "$release_version" != "$version" ]; then
    fail "requested $version but mirror supplied $release_version"
fi
# Pin all remaining downloads to the same release even if latest changes midway.
case "$base_url" in
    "https://github.com/$repo/releases/latest/download")
        base_url="https://github.com/$repo/releases/download/v$release_version" ;;
esac
for package in $packages; do
    [ "$package" = "$first" ] || fetch "$package-installer.sh"
done
for package in $packages; do
    actual_version=$(sed -n 's/^APP_VERSION="\([0-9A-Za-z.+-]*\)"$/\1/p' "$work/$package-installer.sh")
    [ "$actual_version" = "$release_version" ] || fail "$package installer belongs to a different release"
done
has_sums=0
if fetch_optional "SHA256SUMS" && [ -s "$work/SHA256SUMS" ]; then
    has_sums=1
fi
if [ "$verify_attestation" = 1 ]; then
    [ "$has_sums" = 1 ] || fail "--verify-attestation requires SHA256SUMS at $base_url"
    gh attestation verify "$work/SHA256SUMS" --repo "$repo" >/dev/null ||
        fail "attestation verification failed for SHA256SUMS against $repo"
fi
if [ "$has_sums" = 1 ]; then
    for package in $packages; do
        file="$package-installer.sh"
        expected=$(awk -v f="$file" '$2 == f || $2 == "*" f { print $1; exit }' "$work/SHA256SUMS")
        [ -n "$expected" ] || fail "SHA256SUMS has no entry for $file"
        actual=$(sha256sum "$work/$file" | awk '{print $1}')
        [ "$actual" = "$expected" ] || fail "checksum mismatch for $file (expected $expected, got $actual)"
    done
fi
mkdir -p "$work/stage"
export BRANCHYARD_PREFIX="$prefix"
export INSTALLER_DOWNLOAD_URL="$base_url"
export CARGO_DIST_FORCE_INSTALL_DIR="$work/stage"
export INSTALLER_NO_MODIFY_PATH=1
for package in $packages; do
    sh "$work/$package-installer.sh" || fail "$package installation failed; rerun the same command to resume"
done
for binary in by branchyard-server branchyard-bridge; do
    [ -x "$work/stage/$binary" ] ||
        fail "installer did not produce $binary; check the release and rerun"
    "$work/stage/$binary" --version >/dev/null ||
        fail "installed $binary could not execute; check native runtime libraries and rerun the installer"
done
mkdir -p "$prefix/bin"
for binary in by branchyard-server branchyard-bridge; do
    cp "$work/stage/$binary" "$prefix/bin/.$binary.stage.$$" ||
        fail "could not stage $binary into $prefix/bin"
    chmod 0755 "$prefix/bin/.$binary.stage.$$"
done
for binary in by branchyard-server branchyard-bridge; do
    mv -f "$prefix/bin/.$binary.stage.$$" "$prefix/bin/$binary" ||
        fail "could not move $binary into $prefix/bin"
done
if [ "$completions" = 1 ]; then
    mkdir -p "$prefix/share/man/man1"
    if "$prefix/bin/by" man > "$work/by.1" 2>/dev/null && [ -s "$work/by.1" ]; then
        mv -f "$work/by.1" "$prefix/share/man/man1/by.1"
        printf 'Installed manpage into %s/share/man/man1/by.1\n' "$prefix"
    fi
    shell_base=${SHELL:-}
    shell_base=${shell_base##*/}
    for sh_name in bash zsh fish; do
        if [ "$shell_base" = "$sh_name" ] || command -v "$sh_name" >/dev/null 2>&1; then
            case "$sh_name" in
                bash) comp_dst="$prefix/share/bash-completion/completions/by" ;;
                zsh)  comp_dst="$prefix/share/zsh/site-functions/_by" ;;
                fish) comp_dst="$prefix/share/fish/vendor_completions.d/by.fish" ;;
            esac
            mkdir -p "${comp_dst%/*}"
            if "$prefix/bin/by" completions "$sh_name" > "$work/comp-$sh_name" 2>/dev/null && [ -s "$work/comp-$sh_name" ]; then
                mv -f "$work/comp-$sh_name" "$comp_dst"
                printf 'Installed %s completions into %s\n' "$sh_name" "$comp_dst"
            fi
        fi
    done
fi
PATH="$prefix/bin:$orig_path"; export PATH
installed_version=$("$prefix/bin/by" --version)
printf 'Installed %s into %s/bin\n' "$installed_version" "$prefix"
if [ "$os_name" = Darwin ] && command -v xattr >/dev/null 2>&1; then
    if xattr -p com.apple.quarantine "$prefix/bin/by" >/dev/null 2>&1; then
        printf 'Note: macOS quarantine attribute detected. If Gatekeeper blocks execution, run:\n'
        printf '  xattr -d com.apple.quarantine "%s/bin/by" "%s/bin/branchyard-server" "%s/bin/branchyard-bridge"\n' "$prefix" "$prefix" "$prefix"
    fi
fi
in_orig_path=0
case ":$orig_path:" in
    *":$prefix/bin:"*) in_orig_path=1 ;;
esac
if [ "$in_orig_path" = 0 ]; then
    if [ "$no_modify_path" = 0 ] && [ -n "${HOME:-}" ] && [ -d "$HOME" ]; then
        shell_name=${SHELL:-}
        shell_name=${shell_name##*/}
        case "$shell_name" in
            zsh)
                rc_file="${ZDOTDIR:-$HOME}/.zshrc"
                rc_line="export PATH=\"$prefix/bin:\$PATH\""
                ;;
            bash)
                if [ -f "$HOME/.bashrc" ]; then rc_file="$HOME/.bashrc"
                elif [ "$os_name" = Darwin ] && [ -f "$HOME/.bash_profile" ]; then rc_file="$HOME/.bash_profile"
                else rc_file="$HOME/.profile"; fi
                rc_line="export PATH=\"$prefix/bin:\$PATH\""
                ;;
            fish)
                rc_file="${XDG_CONFIG_HOME:-$HOME/.config}/fish/conf.d/branchyard.fish"
                rc_line="fish_add_path \"$prefix/bin\""
                ;;
            *)
                rc_file="$HOME/.profile"
                rc_line="export PATH=\"$prefix/bin:\$PATH\""
                ;;
        esac
        mkdir -p "${rc_file%/*}"
        if [ ! -f "$rc_file" ] || ! grep -F "$prefix/bin" "$rc_file" >/dev/null 2>&1; then
            printf '\n# Branchyard\n%s\n' "$rc_line" >> "$rc_file"
            printf 'Added %s/bin to %s for future shells.\n' "$prefix" "$rc_file"
        fi
    fi
    printf 'For this shell, run:\n  export PATH="%s/bin:$PATH"\n' "$prefix"
fi
if shadow=$(brew_shadow_path); then
    printf 'Note: Homebrew by (%s) is on PATH and may shadow %s/bin/by\n' "$shadow" "$prefix"
fi
if [ "$setup" != no ]; then
    if [ "$yes" = 1 ]; then
        "$prefix/bin/by" setup --yes --up
    elif ( : </dev/tty ) 2>/dev/null; then
        "$prefix/bin/by" setup --guided </dev/tty
    elif [ "$setup" = yes ]; then
        fail "installed successfully; guided setup needs a terminal. Run $prefix/bin/by setup --guided, or rerun with --setup --yes"
    else
        printf 'Next: %s/bin/by setup --guided\n' "$prefix"
    fi
fi
