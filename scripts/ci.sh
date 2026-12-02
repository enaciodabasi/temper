#!/usr/bin/env bash
# Builds the pinned Docker image, checks its tool versions against docker/versions.env, and runs
# format, lint, unit and integration tests inside it (R36).
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
versions="$root/docker/versions.env"
dev_image=${TEMPER_DEV_IMAGE:-temper-dev}
image=${TEMPER_IMAGE:-temper}

# Prints "ok" or "FAIL" for one tool. Its first dotted number must equal `want` or start with
# `want.`, so a major-only pin such as 23 accepts 23.1.6.
check() {
    local label=$1 want=$2 got
    shift 2
    got=$("$@" 2>&1 | grep -oE '[0-9]+\.[0-9]+(\.[0-9]+)?' | head -n 1) || true
    if [[ -n $got && ($got == "$want" || $got == "$want".*) ]]; then
        echo "ok   $label $got"
    else
        echo "FAIL $label: found '${got:-none}', versions.env says $want"
        fail=1
    fi
}

# Runs inside the container, with versions.env loaded into the environment.
versions_check() {
    fail=0
    check clang "$LLVM_VERSION" clang --version
    check clang-tidy "$LLVM_VERSION" clang-tidy --version
    check llvm-profdata "$LLVM_VERSION" llvm-profdata --version
    check llvm-cov "$LLVM_VERSION" llvm-cov --version
    check gcc "$GCC_VERSION" gcc --version
    check g++ "$GCC_VERSION" g++ --version
    check cmake "$CMAKE_VERSION" cmake --version
    check ninja "$NINJA_VERSION" ninja --version
    check cppcheck "$CPPCHECK_VERSION" cppcheck --version
    check rustc "$RUST_VERSION" rustc --version
    return "$fail"
}

# Runs a command in the dev image with the repo mounted and the cargo caches in a volume.
# ThreadSanitizer must disable ASLR through personality(2), which Docker's default seccomp
# profile blocks, so the container runs without a seccomp filter.
in_dev() {
    docker run --rm --security-opt seccomp=unconfined --env-file "$versions" -v "$root:/src" -w /src \
        -v temper-ci-cache:/cache -e CARGO_HOME=/cache/cargo -e CARGO_TARGET_DIR=/cache/target \
        "$dev_image" "$@"
}

main() {
    local build_args=()
    while IFS='=' read -r key value || [[ -n $key ]]; do
        [[ -z $key || $key == \#* ]] || build_args+=(--build-arg "$key=$value")
    done <"$versions"
    local build=(docker build -q -f "$root/docker/Dockerfile" "${build_args[@]}" "$root")

    "${build[@]}" --target dev -t "$dev_image" >/dev/null
    "${build[@]}" -t "$image" >/dev/null
    docker run --rm "$image" temper --version

    in_dev bash -c "$(declare -f check versions_check); versions_check"
    in_dev cargo fmt --check
    in_dev cargo clippy --locked --all-targets -- -D warnings
    in_dev cargo test --locked
}

if [[ ${BASH_SOURCE[0]} == "$0" ]]; then
    main "$@"
fi
