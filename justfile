set shell := ["bash", "-uc"]

# release only: this is a realtime audio path, a debug build risks ring-buffer overruns.
profile := "release"
bin := "target/" + profile + "/meetrs"
app := bin + ".app"
exe := app + "/Contents/MacOS/meetrs"

# macOS only: where `just install` puts things. appdir holds the bundle (TCC consent is keyed
# to it, so it needs a stable home outside target/); bindir holds the PATH entry.
appdir := env("MEETRS_APPDIR", "$HOME/Applications")
bindir := env("MEETRS_BINDIR", "$HOME/.local/bin")
installed := appdir + "/meetrs.app"
installed_exe := installed + "/Contents/MacOS/meetrs"

# list available recipes
default:
    @just --list

# GPU backend compiled into the binary: MEETRS_FEATURES=cuda, ="" for default
# (Vulkan on Linux, Metal on macOS). When MEETRS_FEATURES is unset on Linux,
# auto-detect NVIDIA CUDA so local builds include both Vulkan and CUDA.
gpu_features := if env("MEETRS_FEATURES", "__unset__") != "__unset__" {
    env("MEETRS_FEATURES", "")
} else if os() == "linux" {
    `if command -v nvcc >/dev/null 2>&1 || [ -x /usr/local/cuda/bin/nvcc ]; then echo "cuda"; else echo ""; fi`
} else {
    ""
}

# build the release binary; skipped when nothing changed and the GPU features match
build:
    #!/usr/bin/env bash
    set -euo pipefail
    if [ -x /usr/local/cuda/bin/nvcc ] && ! command -v nvcc >/dev/null 2>&1; then
        export PATH="/usr/local/cuda/bin:$PATH"
    fi
    stamp="{{bin}}.features"
    want="{{gpu_features}}"
    have=$(cat "$stamp" 2>/dev/null || true)
    if [ -x "{{bin}}" ] && [ "$have" = "$want" ] && [ -z "$(find crates Cargo.toml Cargo.lock -newer "{{bin}}" -print -quit)" ]; then
        echo "up to date: {{bin}} (features: ${want:-default})"
        exit 0
    fi
    args=()
    if [ -n "$want" ]; then args=(--features "$want"); fi
    cargo build --release -p meetrs "${args[@]}"
    printf '%s' "$want" > "$stamp"

# rebuild the .app only when missing or the binary is newer than what's bundled
[macos]
bundle: build
    #!/usr/bin/env bash
    if [ ! -e "{{exe}}" ] || [ "{{bin}}" -nt "{{exe}}" ]; then
        ./scripts/bundle.sh {{profile}}
    fi
    # An up-to-date bundle can still predate `just signing-cert`, and `check`/`search`
    # exec *this* copy rather than the installed one — so it has to carry the same
    # identity, or TCC consent ends up split between two of them. --if-needed makes
    # this a no-op once it matches.
    ./scripts/sign.sh --if-needed "{{app}}"

# Deliberately runs the *installed* bundle rather than target/: that is the copy
# System Settings lists and attaches consent to, and it lives at a stable path, so
# launching it is the configuration that was actually granted. meetrs preflights
# capture itself before taking the screen, and refuses to start a session that
# would provably record nothing.
#
# R2 credentials come from a SOPS-encrypted env file (MEETRS_SECRETS, default
# ~/secrets/meetrs.env), injected only into the app's process. If sops, the file,
# or its decryption is unavailable, the app still starts, with uploads off.
#
# build, install, and launch the TUI recorder
[macos]
run: install
    #!/usr/bin/env bash
    secrets="${MEETRS_SECRETS:-$HOME/secrets/meetrs.env}"
    app="{{installed_exe}}"
    start_without_uploads() {
        echo "meetrs: WARNING: $1; starting without R2 credentials, so uploads are off" >&2
        exec "$app"
    }
    command -v sops >/dev/null 2>&1 || start_without_uploads "sops is not installed"
    [ -f "$secrets" ] || start_without_uploads "$secrets not found"
    sops decrypt "$secrets" >/dev/null 2>&1 || start_without_uploads "could not decrypt $secrets"
    exec sops exec-env "$secrets" "\"$app\""

# Same SOPS-injected R2 credentials as the macOS `run` above; no bundle or install step.
# build, then launch the TUI recorder straight from target/release (Linux)
[linux]
run: build
    #!/usr/bin/env bash
    secrets="${MEETRS_SECRETS:-$HOME/secrets/meetrs.env}"
    app="{{bin}}"
    start_without_uploads() {
        echo "meetrs: WARNING: $1; starting without R2 credentials, so uploads are off" >&2
        exec "$app"
    }
    command -v sops >/dev/null 2>&1 || start_without_uploads "sops is not installed"
    [ -f "$secrets" ] || start_without_uploads "$secrets not found"
    sops decrypt "$secrets" >/dev/null 2>&1 || start_without_uploads "could not decrypt $secrets"
    exec sops exec-env "$secrets" "\"$app\""

# build and launch the desktop app, meetrs-gui (same config and recordings as the TUI)
gui:
    #!/usr/bin/env bash
    set -euo pipefail
    if [ -x /usr/local/cuda/bin/nvcc ] && ! command -v nvcc >/dev/null 2>&1; then
        export PATH="/usr/local/cuda/bin:$PATH"
    fi
    exec cargo run --release --locked -p meetrs-gui {{ if gpu_features != "" { "--features " + gpu_features } else { "" } }}

# build, bundle if needed, and run headless calibration (sets MEETRS_SILENCE_RMS)
[macos]
check: bundle
    exec "{{exe}}" --check

# build, then run headless calibration: channel layout and per-leg levels (Linux)
[linux]
check: build
    exec "{{bin}}" --check

# full-text search every transcript: just search "budget OR headcount"
[macos]
search +QUERY: bundle
    exec "{{exe}}" --search {{QUERY}}

# full-text search every transcript (Linux): just search "budget OR headcount"
[linux]
search +QUERY: build
    exec "{{bin}}" --search {{QUERY}}

# rebuild the SQLite index from the JSON on disk (safe: the DB is derived)
[macos]
reindex: bundle
    exec "{{exe}}" --reindex

# rebuild the SQLite index from the JSON on disk (Linux; safe: the DB is derived)
[linux]
reindex: build
    exec "{{bin}}" --reindex

# Deletes a chunk's WAV only after its FLAC verifies; untranscribed chunks are
# left alone. New sessions compress themselves at session end.
#
# Arguments reach the script as "$@" and are quoted with printf %q, so a path
# with spaces or shell characters is passed through as one argument.
#
# upload sessions to R2 now, with the credentials from SOPS: just upload [session-dir...]
[macos]
[positional-arguments]
upload *DIRS: bundle
    #!/usr/bin/env bash
    set -euo pipefail
    secrets="${MEETRS_SECRETS:-$HOME/secrets/meetrs.env}"
    [ -f "$secrets" ] || { echo "no credentials file at $secrets" >&2; exit 1; }
    cmd=$(printf '%q ' "{{exe}}" --upload "$@")
    exec sops exec-env "$secrets" "$cmd"

# upload sessions to R2 now, with the credentials from SOPS (Linux): just upload [session-dir...]
[linux]
[positional-arguments]
upload *DIRS: build
    #!/usr/bin/env bash
    set -euo pipefail
    secrets="${MEETRS_SECRETS:-$HOME/secrets/meetrs.env}"
    [ -f "$secrets" ] || { echo "no credentials file at $secrets" >&2; exit 1; }
    cmd=$(printf '%q ' "{{bin}}" --upload "$@")
    exec sops exec-env "$secrets" "$cmd"

# compress older sessions to FLAC: just compress [session-dir...]
[macos]
[positional-arguments]
compress *DIRS: bundle
    #!/usr/bin/env bash
    set -euo pipefail
    exec "{{exe}}" --compress "$@"

# compress older sessions to FLAC (Linux): just compress [session-dir...]
[linux]
[positional-arguments]
compress *DIRS: build
    #!/usr/bin/env bash
    set -euo pipefail
    exec "{{bin}}" --compress "$@"

# install so `meetrs` works from any directory, recording included
[macos]
install: bundle
    #!/usr/bin/env bash
    set -euo pipefail
    dest="{{installed}}"
    link="{{bindir}}/meetrs"

    # The PATH entry is a symlink INTO the bundle, not a copy of the binary.
    # TCC keys audio consent to the bundle's Info.plist and code signature, so a
    # bare binary on PATH (what `cargo install` produces) can never be granted
    # microphone or system-audio access — see scripts/bundle.sh.
    mkdir -p "{{appdir}}" "{{bindir}}"

    # `just run` installs on every launch, so do nothing when nothing changed:
    # writing a fresh 6MB binary can stall for many seconds behind on-access
    # antivirus, which would otherwise be added to every single launch.
    #
    # Compared by CDHash, not by `cmp`: re-signing the copy below rewrites the CMS
    # blob, so the installed file is never byte-identical to the source even when
    # nothing changed. The CDHash covers the sealed content (executable, plist,
    # identifier) and not that blob, so it is stable across a re-sign and is what
    # actually answers "is the installed bundle this build?".
    cdhash() { codesign -dvvv "$1" 2>&1 | awk -F= '/^CDHash/ { print $2 }'; }
    built="$(cdhash "{{app}}")"
    if [ -n "$built" ] && [ "$built" = "$(cdhash "$dest")" ]; then
        echo "up to date $dest"
    else
        rm -rf "$dest"
        cp -R "{{app}}" "$dest"
        # Re-sign after the copy so the installed bundle's signature covers the
        # files at their final path. Same helper as bundle.sh, so the two cannot
        # drift onto different identities and split the TCC grant between them.
        ./scripts/sign.sh "$dest" >/dev/null
        echo "installed $dest"
    fi
    ln -sfn "{{installed_exe}}" "$link"
    echo "linked    $link"

    case ":$PATH:" in
        *":{{bindir}}:"*) ;;
        *) echo; echo "WARNING: {{bindir}} is not on your PATH — add it or set MEETRS_BINDIR." ;;
    esac

    # A bare `cargo install` binary earlier on PATH would silently take over and
    # fail to record, which is a miserable thing to debug.
    if [ -e "$HOME/.cargo/bin/meetrs" ] && [ ! -L "$HOME/.cargo/bin/meetrs" ]; then
        echo
        echo "NOTE: ~/.cargo/bin/meetrs is a bare binary and cannot get audio consent."
        echo "      Remove it so it can never shadow this install:  cargo uninstall meetrs"
    fi

# No bundle or consent step on Linux, so this just copies the binary.
# copy the release binary onto PATH (Linux; MEETRS_BINDIR, default ~/.local/bin)
[linux]
install: build
    #!/usr/bin/env bash
    set -euo pipefail
    dir="${MEETRS_BINDIR:-$HOME/.local/bin}"
    mkdir -p "$dir"
    install -m 0755 "{{bin}}" "$dir/meetrs"
    echo "installed $dir/meetrs"

    case ":$PATH:" in
        *":$dir:"*) ;;
        *) echo; echo "WARNING: $dir is not on your PATH — add it or set MEETRS_BINDIR." ;;
    esac

    if [ -e "$HOME/.cargo/bin/meetrs" ] && [ "$HOME/.cargo/bin/meetrs" != "$dir/meetrs" ]; then
        echo
        echo "NOTE: ~/.cargo/bin/meetrs exists and may shadow this install on PATH."
        echo "      Remove it if it is stale:  cargo uninstall meetrs"
    fi

# create this machine's local signing identity so audio consent survives
# rebuilds (once per machine; see scripts/sign.sh for why)
[macos]
signing-cert:
    ./scripts/signing-cert.sh

# Default features include Vulkan on Linux and Metal on macOS. `--all-features`
# would add `cuda`, which needs the CUDA SDK.
check_features := ""
# MSRV from Cargo.toml, so the recipe and the manifest cannot drift.
msrv_version := `sed -n 's/^rust-version = "\(.*\)"/\1/p' Cargo.toml`

# check formatting without changing files
fmt:
    cargo fmt --check

# format files
fmt-fix:
    cargo fmt

# lint all targets; warnings fail
lint:
    cargo clippy --workspace --all-targets --locked {{check_features}} -- -D warnings

# build API docs; warnings fail
doc:
    RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --locked {{check_features}}

# run the tests and doctests
test:
    cargo nextest run --workspace --locked
    cargo test --workspace --doc --locked

# check Cargo.lock against RustSec advisories
audit:
    cargo audit

# run the tests on the MSRV toolchain from Cargo.toml
msrv:
    rustup toolchain install {{msrv_version}} --profile minimal --no-self-update
    RUSTUP_TOOLCHAIN={{msrv_version}} cargo test --workspace --locked

# check licenses, bans, advisories and sources
deny:
    cargo deny --all-features check

# scan for vulnerabilities and leaked secrets
trivy:
    trivy fs --scanners vuln,secret --exit-code 1 --skip-dirs target .

# static analysis of the GitHub Actions workflows
zizmor:
    zizmor --min-severity medium .github/workflows

# check that every dependency is audited or exempted
vet:
    cargo vet --locked

# report unsafe usage in the dependency tree (informational)
geiger:
    -cargo geiger

# check this project against the rusty-dev standards
bessemer:
    bessemer

# line coverage from the nextest suite, as lcov.info and a terminal summary
coverage:
    cargo llvm-cov nextest --locked --lcov --output-path lcov.info
    cargo llvm-cov report --summary-only

# mutation-test the lines changed against main, to find weak assertions
mutants:
    git diff origin/main... > /tmp/meetrs-mutants.diff
    cargo mutants --in-diff /tmp/meetrs-mutants.diff

# run every quality and security check; stops on the first failure
ci: fmt lint doc test audit msrv deny trivy zizmor vet geiger bessemer

# delete everything under ~/.meetrs/recordings (asks for confirmation first)
clean-recordings:
    #!/usr/bin/env bash
    dir="$HOME/.meetrs/recordings"
    if [ ! -d "$dir" ]; then
        echo "no recordings dir at $dir"
        exit 0
    fi
    echo "This will permanently delete everything in: $dir"
    ls -la "$dir"
    read -r -p "Type 'yes' to confirm: " confirm
    [ "$confirm" = "yes" ] || { echo "aborted"; exit 1; }
    rm -rf "${dir:?}"/*

# regenerate the dist release workflow after a dist-workspace.toml change, then
# harden it (allow-dirty is lifted for the run, or dist would not rewrite it)
dist-generate:
    #!/usr/bin/env bash
    set -euo pipefail
    sed -i 's/^allow-dirty = \["ci"\]$/#ALLOWDIRTY/' dist-workspace.toml
    trap 'sed -i "s/^#ALLOWDIRTY$/allow-dirty = [\"ci\"]/" dist-workspace.toml' EXIT
    dist generate
    ./scripts/dist-fixup.sh

# build an x86_64 .rpm package under target/packages/ (bundles CUDA when nvcc is present)
[linux]
rpm:
    ./packaging/linux/build-rpm.sh

# build an amd64 .deb package under target/packages/ (bundles CUDA when nvcc is present)
[linux]
deb:
    ./packaging/linux/build-deb.sh

# build an x86_64 AppImage under target/packages/ (bundles CUDA when nvcc is present)
[linux]
appimage:
    ./packaging/linux/build-appimage.sh

# build an x86_64 .flatpak bundle under target/packages/ (bundles CUDA when nvcc is present)
[linux]
flatpak:
    ./packaging/linux/build-flatpak.sh

# build all Linux packages (rpm, deb, appimage, flatpak) under target/packages/
[linux]
packages: rpm deb appimage flatpak

# regenerate PNG and RGBA icons from assets/meetrs-logo.svg
icons:
    ./packaging/linux/generate-icons.sh
