#!/usr/bin/env bash
# run the ci checks in workflow order.
set -euo pipefail
cd "$(dirname "$0")/.."

skipped=()

skip() {
    echo "skipped: $2"
    skipped+=("$1: $2")
}

# list the skips on every exit path. a failing step keeps its own status, and a
# run that skipped a check fails.
report() {
    local status=$?
    if [ "${#skipped[@]}" -gt 0 ]; then
        echo "not all checks ran, install what is missing and run again:" >&2
        printf '  %s\n' "${skipped[@]}" >&2
        if [ "$status" -eq 0 ]; then
            status=1
        fi
    fi
    exit "$status"
}
trap report EXIT

# the ignored tests are the sandbox's. loupe never pulls the image itself.
tests=(--include-ignored)
if ! docker image inspect alpine:3 >/dev/null 2>&1; then
    skip "sandbox tests" "start docker and run: docker pull alpine:3"
    tests=()
fi

echo "==> fmt"
cargo fmt --all -- --check

echo "==> clippy"
cargo clippy --all-targets --all-features -- -D warnings

echo "==> test"
cargo test --all-features -- ${tests[@]+"${tests[@]}"}

echo "==> msrv"
if [[ $'\n'$(rustup toolchain list 2>/dev/null) == *$'\n1.95'* ]]; then
    cargo +1.95 check --all-targets --all-features
else
    skip "msrv" "rustup toolchain install 1.95"
fi

echo "==> doc"
RUSTDOCFLAGS="-D warnings" cargo doc --no-deps

echo "==> deny"
if command -v cargo-deny >/dev/null 2>&1; then
    cargo deny check
else
    skip "deny" "cargo install cargo-deny"
fi

# unsafe code differs by platform, and the lock file is from linux. elsewhere this is left to ci.
echo "==> unsafe budget"
if [ "$(uname)" != Linux ]; then
    echo "only on linux"
elif command -v unsafe-budget >/dev/null 2>&1; then
    unsafe-budget check
else
    skip "unsafe budget" "cargo install unsafe-budget"
fi

echo "==> coverage"
if cargo llvm-cov --version >/dev/null 2>&1; then
    cargo llvm-cov --all-features --summary-only --fail-under-lines 80 -- ${tests[@]+"${tests[@]}"}
else
    skip "coverage" "cargo install cargo-llvm-cov"
fi
