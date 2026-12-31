#!/usr/bin/env bash
# Runs the checks that every change must pass.
#
#   scripts/check.sh              check this project
#   scripts/check.sh --self-test  prove that each check catches a planted mistake
#
# Test-only code must never reach a release build. The release check finds it by
# these rules, so new test-only code has to follow them:
#   - it is in crates/testpeer/ or experiments/, or
#   - its file has a line starting with "//! TEST ONLY", or
#   - it is behind a Cargo feature whose name starts with "test-".
set -uo pipefail

# The DHT experiment isn't in the workspace, so it is checked separately.
experiment=(--manifest-path experiments/dht/Cargo.toml --locked)

# --- The checks. Each runs in the project folder and fails if it finds a problem.

check_tests() {
    local status=0
    cargo test "${experiment[@]}" --all-features --no-fail-fast || status=1
    cargo test --workspace --all-features --no-fail-fast || status=1
    return "$status"
}

check_lint() {
    cargo clippy --workspace --all-targets --all-features -- -D warnings &&
        cargo clippy "${experiment[@]}" --all-targets --all-features -- -D warnings
}

# clippy.toml lists what is banned. --force-warn reports it even inside #[allow],
# but only as a warning, so this looks for the warnings. The first run sees the
# code exactly as a release has it, the others see everything else.
check_network() {
    local flags=(--force-warn clippy::disallowed_types --force-warn clippy::disallowed_methods)
    local output
    output=$(
        cargo clippy --release -- "${flags[@]}" 2>&1 &&
            cargo clippy --workspace --all-targets --all-features -- "${flags[@]}" 2>&1 &&
            cargo clippy "${experiment[@]}" --all-targets --all-features -- "${flags[@]}" 2>&1
    )
    local status=$?
    printf '%s\n' "$output"
    [[ $status -eq 0 && $output != *"use of a disallowed"* ]]
}

check_audit() {
    if [[ ! -f .cargo/audit.toml ]]; then
        echo ".cargo/audit.toml is missing. Without it, cargo audit uses your personal settings."
        return 1
    fi
    # Only a list of advisories with reasons is allowed. Other settings, such as
    # severity_threshold, could hide a vulnerability without naming it.
    awk '
        /^[[:space:]]*(#.*)?$/ || /^\[advisories\]$/ || /^ignore = \[$/ || /^\]$/ { next }
        /^[[:space:]]*"[A-Z]+-[0-9A-Za-z-]+",?[[:space:]]*#[[:space:]]*[^[:space:]]/ { next }
        /^[[:space:]]*"[A-Z]+-[0-9A-Za-z-]+",?[[:space:]]*#?[[:space:]]*$/ {
            print ".cargo/audit.toml line " NR ": ignored without a reason: " $0; bad = 1; next
        }
        { print ".cargo/audit.toml line " NR ": not allowed here: " $0; bad = 1 }
        END { exit bad }
    ' .cargo/audit.toml || return 1
    cargo audit && cargo audit --file experiments/dht/Cargo.lock
}

check_release() {
    local features
    features=$(cargo tree --edges normal,build --prefix none --format '{p}|{f}') || return 1
    # Only this workspace's crates are listed with a folder.
    if grep -F "($PWD/" <<<"$features" | grep -E '\|(.*,)?test-'; then
        echo "The release build turns on the test-only features above."
        return 1
    fi

    # Cargo writes a .d file next to each program, listing the source files in it.
    rm -f target/release/*.d
    cargo build --release || return 1
    local list words file programs=0 found=0
    for list in target/release/*.d; do
        [[ -f $list ]] || continue
        programs=$((programs + 1))
        # No -r, because the list escapes spaces in names with a backslash.
        # shellcheck disable=SC2162
        while read -a words; do
            for file in "${words[@]:1}"; do
                file=$(realpath -- "$file") || return 1
                if [[ $file == "$PWD"/crates/testpeer/* || $file == "$PWD"/experiments/* ]] ||
                    grep -q '^//! TEST ONLY' "$file"; then
                    echo "The release build contains test-only code: ${file#"$PWD"/}"
                    found=1
                fi
            done
        done <"$list"
    done
    if [[ $programs -eq 0 ]]; then
        echo "Found no list of source files in target/release, so its contents can't be checked."
        return 1
    fi
    return "$found"
}

# --- Running them

need() { # <how to install it> <tool>, which can be a cargo subcommand
    local how=$1
    shift
    "$@" --version >/dev/null 2>&1 && return
    echo "Missing tool: $*. To install it: $how"
    return 1
}

check_tools() {
    local ok=0
    need "sudo apt install git" git || ok=1
    need "sudo apt install build-essential" cc || ok=1
    # The tests start real nodes, which need these.
    need "sudo apt install passt" pasta || ok=1
    need "sudo apt install nftables" nft || ok=1
    need "sudo apt install tcpdump" tcpdump || ok=1
    need "sudo apt install curl" curl || ok=1
    need "sudo apt install git-lfs" git lfs || ok=1
    # They also type passphrases in a terminal, which this provides.
    need "sudo apt install bsdutils" script || ok=1
    need "see https://rustup.rs" cargo || return 1
    need "rustup component add clippy" cargo clippy || ok=1
    need "cargo install cargo-audit --locked" cargo audit || ok=1
    return "$ok"
}

run() { # <name> <check>
    local output
    if output=$("$2" 2>&1); then
        echo "pass  $1"
    else
        printf '%s\n' "$output"
        echo "FAIL  $1"
        failed=1
    fi
}

print_ignored() {
    local ignored
    ignored=$(sed -nE 's/^[[:space:]]*"([^"]+)",?[[:space:]]*#[[:space:]]*(.+)$/  \1: \2/p' .cargo/audit.toml 2>/dev/null)
    if [[ -n $ignored ]]; then
        printf 'Ignored vulnerabilities:\n%s\n' "$ignored"
    else
        echo "Ignored vulnerabilities: none"
    fi
}

run_checks() {
    failed=0
    run "tests" check_tests
    run "lint" check_lint
    run "no direct connections or hostname lookups" check_network
    run "no known vulnerabilities" check_audit
    run "no test code in the release build" check_release
    print_ignored
    if [[ $failed -ne 0 ]]; then
        echo "Some checks FAILED."
        return 1
    fi
    echo "All checks passed."
}

# --- Self-test. Each mistake is planted in a fresh copy of the project.

plant_failing_test() {
    echo '#[test] fn planted_failing_test() { panic!(); }' >>crates/net/src/lib.rs
}
plant_lint_warning() {
    echo 'pub fn planted_warning(x: bool) -> bool { x == true }' >>crates/net/src/lib.rs
}
plant_vulnerable_crate() {
    printf '\n[[package]]\nname = "smallvec"\nversion = "1.6.0"\nsource = "%s"\n' \
        "registry+https://github.com/rust-lang/crates.io-index" >>Cargo.lock
}
plant_ignore_without_reason() {
    plant_vulnerable_crate
    sed -i 's/^ignore = \[$/&\n    "RUSTSEC-2021-0003",/' .cargo/audit.toml
}
plant_direct_connection() {
    echo 'pub fn planted() { let _ = std::net::TcpStream::connect("192.0.2.1:9"); }' >>crates/cli/src/main.rs
}
plant_allowed_connection() {
    echo '#[allow(clippy::all)]' >>crates/cli/src/main.rs
    plant_direct_connection
}
plant_hostname_lookup() {
    echo 'pub fn planted() { let _ = std::net::ToSocketAddrs::to_socket_addrs("example.com:80"); }' >>crates/cli/src/main.rs
}
plant_test_transport() {
    sed -i '/^#\[cfg(feature = "test-transport")\]$/d' crates/net/src/lib.rs
}
plant_test_feature() {
    sed -i 's/^\[features\]$/&\ndefault = ["test-transport"]/' crates/net/Cargo.toml
}
plant_test_peer() {
    sed -i 's|^default-members = \["crates/cli"|&, "crates/testpeer"|' Cargo.toml
}
plant_experiment() {
    sed -i 's|^\[dependencies\]$|&\ndht-experiment = { path = "../../experiments/dht" }|' crates/cli/Cargo.toml
    # A crate can't be used from two workspaces.
    sed -i '/^\[workspace\]$/d' experiments/dht/Cargo.toml
    echo 'pub use dht_experiment::table;' >>crates/cli/src/lib.rs
}
plant_experiment_connection() {
    echo 'pub fn planted() { let _ = std::net::TcpStream::connect("192.0.2.1:9"); }' >>experiments/dht/src/lib.rs
}
plant_short_waits() {
    printf '//! TEST ONLY: planted\npub const SYNC_SECONDS: u64 = 1;\n' >crates/net/src/planted_waits.rs
    echo 'pub mod planted_waits;' >>crates/net/src/lib.rs
}

# The check must fail and its output must match <evidence>, so that failing for
# some unrelated reason doesn't count.
catches() { # <mistake> <check> <evidence> <plant>
    # Everything but target/ is replaced. New file times make cargo rebuild it.
    find "$copy" -mindepth 1 -maxdepth 1 ! -name target -exec rm -rf {} +
    cp -r "$original/." "$copy/"
    local output status
    output=$(cd "$copy" && "$4" && "$2" 2>&1)
    status=$?
    if [[ $status -ne 0 ]] && grep -qE -- "$3" <<<"$output"; then
        echo "caught      $1"
    else
        printf '%s\n' "$output"
        echo "NOT CAUGHT  $1"
        failed=1
    fi
}

self_test() {
    # The build takes several GB, and /tmp is often kept in memory.
    temp=$(realpath -- "$(mktemp -d -p "${TMPDIR:-/var/tmp}")") || return 1
    trap 'rm -rf -- "$temp"' EXIT
    original=$temp/original copy=$temp/copy
    mkdir "$original" "$copy"
    # Everything git tracks or would add, as it is now, without build output.
    git ls-files -z --cached --others --exclude-standard |
        while IFS= read -r -d '' file; do
            if [[ -e $file ]]; then cp --parents -- "$file" "$original/"; fi
        done || return 1

    echo "Planting mistakes in a temporary copy of the project..."
    failed=0
    catches "a failing test" check_tests 'planted_failing_test \.\.\. FAILED' plant_failing_test
    catches "a lint warning" check_lint 'x == true' plant_lint_warning
    catches "a crate with a known vulnerability" check_audit 'RUSTSEC-2021-0003' plant_vulnerable_crate
    catches "a vulnerability ignored without a reason" check_audit \
        'without a reason: .*RUSTSEC-2021-0003' plant_ignore_without_reason
    catches "a direct connection" check_network 'disallowed type `std::net::TcpStream`' plant_direct_connection
    catches "a direct connection with the lint turned off" check_network \
        'disallowed type `std::net::TcpStream`' plant_allowed_connection
    catches "a hostname lookup" check_network 'disallowed method `std::net::ToSocketAddrs' plant_hostname_lookup
    catches "the test transport in a release build" check_release \
        'test-only code: crates/net/src/loopback.rs' plant_test_transport
    catches "a test-only feature in a release build" check_release 'test-only features' plant_test_feature
    catches "the test peer in a release build" check_release \
        'test-only code: crates/testpeer/src/main.rs' plant_test_peer
    catches "a direct connection in the DHT experiment" check_network \
        'disallowed type `std::net::TcpStream`' plant_experiment_connection
    catches "the DHT experiment in a release build" check_release \
        'test-only code: experiments/dht/src/table.rs' plant_experiment
    catches "shortened waiting times in a release build" check_release \
        'test-only code: crates/net/src/planted_waits.rs' plant_short_waits
    if [[ $failed -ne 0 ]]; then
        echo "Some mistakes were NOT CAUGHT."
        return 1
    fi
    echo "Every planted mistake was caught."
}

cd "$(dirname -- "${BASH_SOURCE[0]}")/.." || exit 1
cd "$(pwd -P)" || exit 1
# Keep personal cargo settings from moving the build output or the lint list.
unset CARGO_BUILD_TARGET CLIPPY_CONF_DIR
export CARGO_TARGET_DIR=target CLIPPY_CONF_DIR=.

case "$#:${1:-}" in
0:) check_tools && run_checks ;;
1:--self-test) check_tools && self_test ;;
*)
    echo "Usage: scripts/check.sh [--self-test]" >&2
    exit 2
    ;;
esac
