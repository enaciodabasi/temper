#!/usr/bin/env bash
# Builds the pinned Docker image, checks its tool versions against docker/versions.env, and runs
# format, lint, unit and integration tests inside it (R36).
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
versions="$root/docker/versions.env"
dev_image=${TEMPER_DEV_IMAGE:-temper-dev}
image=${TEMPER_IMAGE:-temper}

# Prints "ok" or "FAIL" for one tool. The first dotted number in `text` must equal `want` or
# start with `want.`, so a major-only pin such as 23 accepts 23.1.6.
check() {
    local label=$1 want=$2 text=$3 got
    got=$(grep -oE '[0-9]+\.[0-9]+(\.[0-9]+)?' <<<"$text" | head -n 1) || true
    if [[ -n $got && ($got == "$want" || $got == "$want".*) ]]; then
        echo "ok   $label $got"
    else
        echo "FAIL $label: found '${got:-none}', versions.env says $want"
        fail=1
    fi
}

# Compares the versions `temper doctor` reports in the final image with versions.env. Doctor
# itself exits 3, which stops this script, when a tool is missing.
versions_check() {
    local report
    report=$(docker run --rm "$image" bash -c \
        'mkdir /tmp/p && echo "project(p)" >/tmp/p/CMakeLists.txt && temper -C /tmp/p doctor')
    echo "$report"
    # shellcheck source=../docker/versions.env
    . "$versions"
    tool() { awk -v t="$1" '$1 == t' <<<"$report"; }
    fail=0
    check clang "$LLVM_VERSION" "$(tool clang)"
    check clang-tidy "$LLVM_VERSION" "$(tool clang-tidy)"
    check clang-format "$LLVM_VERSION" "$(tool clang-format)"
    check llvm-profdata "$LLVM_VERSION" "$(tool llvm-profdata)"
    check llvm-cov "$LLVM_VERSION" "$(tool llvm-cov)"
    check gcc "$GCC_VERSION" "$(tool gcc)"
    check g++ "$GCC_VERSION" "$(tool g++)"
    check cmake "$CMAKE_VERSION" "$(tool cmake)"
    check ninja "$NINJA_VERSION" "$(tool ninja)"
    check cppcheck "$CPPCHECK_VERSION" "$(tool cppcheck)"
    check rustc "$RUST_VERSION" "$(in_dev rustc --version)"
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
    versions_check
    in_dev cargo fmt --check
    in_dev cargo clippy --locked --all-targets -- -D warnings
    in_dev cargo test --locked
}

if [[ ${BASH_SOURCE[0]} == "$0" ]]; then
    main "$@"
fi
