# temper

Static analysis, sanitizers, coverage, and benchmarks for CMake C++ projects (C++23 and earlier),
in one CLI binary (GPL-3.0-only).

- **`init`**: inspect the CMake project and available tools to scaffold `temper.toml` (and
  optionally a starter `.github/workflows/temper.yml`).
- **`doctor`**: inspect the project, compilers, C++ standard, and installed tools.
- **`static`**: run `clang-tidy`, `cppcheck`, and optional `gcc-analyzer`, normalize and
  fingerprint findings, apply `.temper/baseline.json`, and emit SARIF 2.1.0 + JSON/Markdown reports.
- **`dynamic`**: build and run CTest under `asan-ubsan`, `tsan`, and `coverage` (GCC `gcov` or
  LLVM `llvm-cov`), classify sanitizer logs, and gate on defects or minimum line coverage.
- **`bench`**: discover and run benchmark executables or custom commands (Google Benchmark, Catch2,
  nanobench, or custom temper JSON), probe CPU noise, optionally pin to a CPU, and compare
  `--base REF` against the working tree or `--head REF` in temporary git worktrees using a
  two-sided Mann-Whitney U test.
- **`size`**: build Release binaries, measure `.text`/`.rodata`/`.data`/`.bss`, stripped size, and
  demangled top symbols (`llvm-size`/`size`, `llvm-nm`/`nm`, `llvm-strip`/`strip`), and gate
  regressions or template bloat against `--base REF` or `max_bytes`.
- **`abi`**: inspect exported symbols of shared libraries (`.so`) using `llvm-nm`/`nm -D` and
  optional `abidiff` (`libabigail`), and gate accidental ABI breaks against `--base REF`.
- **`build-time`**: profile compile times via `.ninja_log` and Clang `-ftime-trace`, report slowest
  translation units, heaviest headers, and heaviest template instantiations, and gate compile-time
  regressions against `--base REF` or absolute millisecond limits.
- **`check`**: run `static`, `dynamic`, and optionally `bench` in one command and write a unified
  summary report under `<out>/check/`.

> **Security note:** `temper` invokes your project's CMake configure, build, test suite, and
> benchmark binaries directly. It does **not** sandbox project code. Run untrusted projects inside
> a container or isolated CI runner.

## Installation

### Prebuilt Linux binaries (GitHub Releases)

Static musl tarballs (`x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl`) plus
`SHA256SUMS.txt` are published on GitHub Releases for every `v*` tag:

```sh
curl -fsSLO "https://github.com/<owner>/temper/releases/download/v0.3.0/temper-v0.3.0-x86_64-unknown-linux-musl.tar.gz"
tar -xzf temper-v0.3.0-x86_64-unknown-linux-musl.tar.gz
install -m 0755 temper-v0.3.0-x86_64-unknown-linux-musl/temper ~/.local/bin/temper
```

### From source (Rust 1.85+)

```sh
cargo install --path .
```

Host installs need the C++ tools you plan to use (`cmake`, `ninja`, `clang-tidy`, `cppcheck`,
`clang++`/`g++`, `gcov`, `llvm-profdata`, `llvm-cov`, `git`, and optionally `taskset`).

### Docker image (recommended)

`docker/Dockerfile` builds a self-contained Ubuntu 24.04 image with pinned LLVM 23, GCC 15,
CMake 4.5, Ninja, cppcheck, and `temper` preinstalled (versions come from `docker/versions.env`):

```sh
# Build and verify the pinned image:
./scripts/ci.sh
# Or build the image directly with docker/versions.env build args:
docker build -f docker/Dockerfile \
  $(sed -E '/^(#|$)/d; s/^/--build-arg /' docker/versions.env) \
  -t temper .

# Or run transparently from the host with bind mounts, seccomp=unconfined, and UID mapping:
temper --docker doctor
temper --docker check
temper --docker-image temper static

# Equivalent manual docker invocation:
docker run --rm --security-opt seccomp=unconfined \
  -v "$PWD:/src:ro" -v "$PWD/.temper/out:/out" \
  temper temper -C /src --out /out doctor
```

`--docker` mounts the project root read-only (`/work:ro`, or read-write for `init`, `--fix`,
`--update-baseline`, and `--base`), mounts the output directory at `/out`, passes
`--security-opt seccomp=unconfined` (needed for `tsan`), and maps `--user <uid>:<gid>` on Unix so
build artifacts and mode-0600 sanitizer logs remain owned by the host user. Set `TEMPER_IMAGE` or
pass `--docker-image IMAGE` to override the default `temper` image.

## Quick start

```sh
temper init
temper doctor
temper check
temper static --update-baseline
temper static
temper dynamic --profiles asan-ubsan,tsan,coverage
temper bench
temper bench --base main
```

All outputs stay under `.temper/out/` (ignored via `.temper/out/.gitignore`), except
`.temper/baseline.json` (committed) and temporary git worktrees removed before exit.

## Subcommands

Global flags (accepted before or after the subcommand):

- `-C DIR` — project root (default: `.`)
- `--out DIR` — output directory (default: `<DIR>/.temper/out`)
- `--jobs N` — parallel jobs (default: available CPUs)
- `--config FILE` — configuration file (default: `<DIR>/temper.toml`)
- `-v` / `--verbose` — increase verbosity
- `--docker` — run inside the pinned `temper` Docker image with bind mounts, `seccomp=unconfined`, and host UID/GID mapping
- `--docker-image IMAGE` — Docker image to use (implies `--docker`; overrides `TEMPER_IMAGE`, default: `temper`)
- `--annotations MODE` — GitHub Actions inline PR annotations (`auto` emits when `GITHUB_ACTIONS=true`, `github` always emits, `none` disables; default: `auto`). Emits `::error`/`::warning`/`::notice` for `new` findings (skipping baselined findings) and file-less `::error` commands for non-finding gate failures.

### `temper init`

Inspects `CMakeLists.txt`, `CMakePresets.json`, common third-party directories, and installed tools
to generate a starter `temper.toml`. Refuses to overwrite existing files unless `--force` is
passed. Pass `--ci` to also scaffold `.github/workflows/temper.yml`.

```sh
temper init
temper init --ci --force
```

### `temper doctor`

Checks for `CMakeLists.txt`, detects the project C++ standard, and probes all supported tools and
compilers.

```sh
temper -C path/to/project doctor
```

### `temper static`

Builds the `static` profile, rewrites `compile_commands.json` for Clang if needed, runs the
selected analyzers, applies `.temper/baseline.json`, and writes `<out>/static/findings.sarif`,
`<out>/static/report.json`, and `<out>/static/report.md`.

Pass `--changed-since REF` to analyze only translation units changed since `REF` (including
untracked files and units that include a changed header via Ninja `.ninja_deps`; falls back to
all units if a header changed without Ninja dependency data). Cannot be combined with
`--update-baseline`.

Pass `--fix` to apply automatic in-place fixes for tools that support it (`clang-format -i`,
`clang-tidy --fix`).

```sh
temper static --tools clang-tidy,cppcheck,gcc-analyzer,clang-format,iwyu,compiler-warnings --fail-on warning
temper static --tools clang-format,clang-tidy --fix
temper static --changed-since main
temper static --update-baseline
```

### `temper dynamic`

Builds and runs CTest (or direct GoogleTest / Catch2 binaries configured via `[[dynamic.target]]`)
for each selected profile (`asan-ubsan`, `tsan`, `msan`, `valgrind`, `coverage`), parses sanitizer
reports, Valgrind XML, and JUnit XML, computes GCC (`gcov`) or LLVM (`llvm-cov`) line/function
coverage, and writes `<out>/dynamic/findings.sarif`, `<out>/dynamic/report.json`,
`<out>/dynamic/report.md`, and `<out>/dynamic/lcov.info` (when `coverage` runs). `msan` requires
Clang (skips on GCC projects); `valgrind` works with both GCC and Clang. Pass `--remote NAME` to
cross-compile locally, stage and run tests on a named `[remotes.<NAME>]` SSH board, and pull
sanitizer logs / Valgrind XML / coverage artifacts back for local parsing and gating. When
`[[dynamic.target]]` is set, it replaces CTest for both `temper dynamic` and `temper mem` (and
`ctest` is no longer required).

```sh
temper dynamic --profiles asan-ubsan,tsan,coverage
temper dynamic --profiles coverage --changed-since main
temper dynamic --profiles msan,valgrind
temper dynamic --profiles asan-ubsan,coverage --remote rpi4
```

### `temper bench`

Builds the `bench` (`Release`) profile (unless `bench.skip_build = true`), runs benchmark targets,
probes CPU governor/boost/load, and writes `<out>/bench/report.json` and `<out>/bench/report.md`.

- **Harnesses**: auto-discovers Google Benchmark executables via the CMake File API (or uses
  `bench.targets`), or configure per-target harnesses with `[[bench.target]]` (which replaces
  auto-discovery):
  - `google-benchmark` (default): `--benchmark_format=json` / `--benchmark_out`.
  - `catch2`: Catch2 v2/v3 `--reporter xml --out <file>` (defaults to `repeat = "external"`).
  - `nanobench`: parses `ankerl::nanobench::templates::json()` from stdout or file.
  - `custom`: parses simple temper JSON (`{"version": "...", "benchmarks": [...]}` or bare `[...]`,
    where each entry has `"name"` and `"time_ns"`, `"samples_ns"`, or `"time"`/`"samples"` with
    optional `"unit": "ns"|"us"|"ms"|"s"`).
  - External commands/scripts (`command = [...]`) can be used instead of CMake targets (and paired
    with `bench.skip_build = true` to skip CMake builds). Placeholders `{repetitions}`, `{filter}`,
    `{out}`, `{build_dir}`, `{source_dir}` and env vars `TEMPER_REPETITIONS`, `TEMPER_FILTER`,
    `TEMPER_OUT`, `TEMPER_BUILD_DIR`, `TEMPER_SOURCE_DIR` are supported.
- Without `--base`: runs the head side once and reports median and CV per benchmark (no gate).
- With `--base REF`: checks out `REF` (and optional `--head REF`) in detached worktrees, runs
  alternating rounds, computes two-sided Mann-Whitney U p-values, lists added/removed benchmarks
  without gating on them, and fails the gate on any regression.
- With `--remote NAME[,NAME...]`: cross-compiles locally using `[remotes.<NAME>]` overrides,
  stages CMake binaries (and in-tree shared libraries) once over multiplexed SSH, runs rounds on the
  target board with board locking and thermal/frequency checks, and cleans up the remote staging
  directory on exit or `SIGINT`/`SIGTERM`. Pass multiple comma-separated targets (including
  `local`) for a cross-architecture matrix report. External `command` targets are rejected with
  `--remote`.

```sh
temper bench --filter BM_Sum
temper bench --remote rpi4 --base main --filter BM_Sum
temper bench --remote local,rpi4 --base main --filter BM_Sum
temper bench --base HEAD~1 --head HEAD --filter BM_Sum
```

### `temper size`

Builds the `size` (`Release`) profile, discovers executable and shared-library targets via the
CMake File API (or uses `size.targets` / `--targets`), measures `.text`/`.rodata`/`.data`/`.bss`
sections (`llvm-size`/`size`), stripped binary size (`llvm-strip`/`strip`), and demangled top
symbols (`llvm-nm`/`nm`), and writes `<out>/size/report.json` and `<out>/size/report.md`.

- Without `--base`: reports per-target section breakdowns, stripped/file sizes, and top symbols
  (gates if `[size].max_bytes` is configured).
- With `--base REF`: builds `REF` (and optional `--head REF`) in detached worktrees, computes
  section/stripped/symbol deltas (tagging template instantiations), and fails the gate on
  regressions exceeding `max_delta_pct`, `max_delta_bytes`, or `max_bytes`.
- With `--remote NAME`: cross-compiles locally using `[remotes.<NAME>]` toolchain overrides and
  inspects the resulting ELF binaries.

```sh
temper size
temper size --base main --targets app
temper size --base HEAD~1 --head HEAD --remote rpi4
```

### `temper abi`

Builds the `abi` (`RelWithDebInfo`) profile, discovers shared-library targets via the CMake File
API (or uses `abi.targets` / `--targets`), inspects exported dynamic symbols (`llvm-nm`/`nm -D`),
optionally runs `abidiff` (`libabigail`) when installed, and writes `<out>/abi/report.json` and
`<out>/abi/report.md`.

- Without `--base`: lists each shared library's exported symbol inventory (no gate).
- With `--base REF`: builds `REF` (and optional `--head REF`) in detached worktrees, detects
  removed symbols, symbol category changes, data/vtable object size changes, and optional `abidiff`
  incompatibilities, and fails the gate on any breaking change.
- With `--remote NAME`: cross-compiles locally using `[remotes.<NAME>]` toolchain overrides and
  inspects the resulting shared libraries.

```sh
temper abi
temper abi --base main --targets core
temper abi --base HEAD~1 --head HEAD --remote rpi4
```

### `temper build-time`

Runs a clean `build-time` (`Release`, compiler launchers disabled) build, parses per-translation-unit
compile durations from `.ninja_log` and (when compiling with Clang) injects `-ftime-trace` to
aggregate heaviest `#include`d headers and C++ template instantiations, writing
`<out>/build-time/report.json` and `<out>/build-time/report.md`.

- Without `--base`: reports wall-clock build time, total TU compile time, slowest translation units,
  heaviest headers, and heaviest template instantiations; gates against optional `max_total_ms` /
  `max_tu_ms`.
- With `--base REF`: builds `REF` (and optional `--head REF`) in detached worktrees, reports slowest
  regressing translation units, and gates total compile-time growth against `max_delta_pct` /
  `max_delta_ms`.

```sh
temper build-time
temper build-time --top 20
temper build-time --base main
```

### `temper mem`

Builds the `mem` (`RelWithDebInfo`) profile, runs CTest test cases under Valgrind DHAT
(`valgrind --tool=dhat`), and writes `<out>/mem/report.json` and `<out>/mem/report.md`.

- Without `--base`: reports per-test peak heap (`At t-gmax`), total allocated bytes, allocation
  count, bytes live at exit, and top allocation sites; gates against optional `max_peak_bytes`,
  `max_total_bytes`, and `max_allocs`.
- With `--base REF`: builds `REF` (and optional `--head REF`) in detached worktrees and gates
  peak heap, total allocated bytes, and allocation count regressions against `max_peak_delta_pct`,
  `max_peak_delta_bytes`, `max_total_delta_pct`, `max_allocs_delta_pct`, and any absolute ceilings.

```sh
temper mem
temper mem --filter alloc
temper mem --base main --top 15
```

### `temper check`

Runs the configured quality gates (`static` and `dynamic` by default; `size`, `abi`, `build-time`,
and `bench` via `[check].stages` or `--size`, `--abi`, `--build-time`, `--bench`) in a single
invocation, writing each stage's normal reports plus a combined summary at `<out>/check/report.json`
and `<out>/check/report.md` (appended to `GITHUB_STEP_SUMMARY`). Use `--skip-static` or
`--skip-dynamic` to narrow stages, and `--fail-fast` (or `[check].fail_fast = true`) to stop after
the first failing stage.

```sh
temper check
temper check --changed-since main --fail-fast
temper check --size --abi --build-time --base main
temper check --bench --base main --filter BM_Sum
```

## Configuration (`temper.toml`)

Every section and key is optional; missing keys use the defaults shown below. Unknown keys or
invalid values exit with code `2` and cite `temper.toml:LINE`.

```toml
[project]
# source_dir = "."          # relative to project root
# preset = ""               # CMake configure preset
# toolchain_file = ""       # CMake toolchain file (e.g. vcpkg.cmake)
cmake_args = []             # extra arguments passed to cmake configure
# generator = "Ninja"       # defaults to Ninja when available
compiler_launcher = "auto"  # "auto" | "ccache" | "sccache" | "none"

[static]
tools = ["clang-tidy", "cppcheck"]   # also supports "gcc-analyzer", "clang-format", "iwyu", "compiler-warnings"
exclude = []                         # glob patterns relative to project root
fail_on = "warning"                  # "note" | "warning" | "error"
# clang_tidy_checks = ""             # overrides default checks
clang_tidy_cache = true              # content-addressed per-TU cache (requires Ninja deps)
cppcheck_args = []                   # extra arguments passed to cppcheck
cppcheck_exclude = []                # glob patterns skipped by cppcheck only
iwyu_args = []                       # extra arguments passed to include-what-you-use
compiler_warning_flags = []          # extra warning flags for compiler-warnings (e.g. ["-Wall", "-Wextra"])

[dynamic]
profiles = ["asan-ubsan", "tsan"]    # also supports "msan", "valgrind", "coverage"
exclude = []                         # glob patterns excluded from coverage
ctest_args = []                      # extra arguments passed to ctest
test_timeout_s = 300                 # per-test timeout in seconds
# min_line_coverage = 80.0           # optional percentage gate (0..=100)
# min_diff_line_coverage = 80.0      # optional diff coverage gate (requires --changed-since REF)
# lsan_suppressions = "lsan.supp"    # optional LSan suppression file
# tsan_suppressions = "tsan.supp"    # optional TSan suppression file
# ubsan_suppressions = "ubsan.supp"  # optional UBSan suppression file
# valgrind_suppressions = "vg.supp"  # optional Valgrind suppression file
valgrind_args = []                   # extra arguments passed to valgrind

# Non-CTest test runners (replaces CTest for `dynamic` and `mem` when present):
# [[dynamic.target]]
# name = "unit_tests"                # unique display/log name (and default CMake target)
# target = "unit_tests_exe"          # optional CMake target override
# runner = "gtest"                   # "gtest" (default) | "catch2"
# args = ["--gtest_filter=Math.*"]   # extra CLI args passed to the test binary
# env = { TEST_MODE = "fast" }       # extra environment variables

[bench]
targets = []                # empty = auto-discover executables linking benchmark (mutually exclusive with [[bench.target]])
skip_build = false          # true = skip CMake configure/build (requires all [[bench.target]] entries to use `command`)
repetitions = 10            # repetitions per round (internal or external)
rounds = 3                  # alternating rounds for --base comparison
alpha = 0.05                # Mann-Whitney U significance level
threshold_pct = 5.0         # minimum relative delta (%) to classify
# cpu = 0                   # optional CPU index for taskset -c pinning

# Per-target harness configuration (replaces auto-discovery when present):
# [[bench.target]]
# name = "my_catch2_bench"              # unique display/log name (and default CMake target)
# target = "my_catch2_exe"              # optional CMake target override (mutually exclusive with `command`)
# harness = "catch2"                    # "google-benchmark" (default) | "catch2" | "nanobench" | "custom"
# args = ["--benchmark-samples", "50"]  # supports {repetitions}, {out}, {build_dir}, {source_dir}
# filter_args = ["--filter", "{filter}"]# appended only when --filter is passed
# env = { MODE = "fast" }               # extra env vars (TEMPER_* are always injected)
# output = "file"                       # "stdout" | "file" (defaults: file for gbench/catch2, stdout for nanobench/custom)
# repeat = "external"                   # "internal" | "external" (defaults: external for catch2, internal for others)
#
# [[bench.target]]
# name = "custom_script"
# command = ["python3", "bench/run.py"] # external command (local-only; rejected with --remote)
# harness = "custom"

[size]
targets = []                # empty = auto-discover executables (and shared libraries)
max_delta_pct = 5.0         # maximum allowed growth (%) in --base comparison
# max_delta_bytes = 4096    # optional maximum allowed growth (bytes) in --base comparison
# max_bytes = 1048576       # optional absolute size ceiling (bytes, gates head-only too)
top_symbols = 15            # top symbols or symbol deltas to include per target
include_shared_libs = true  # include shared libraries when auto-discovering targets

[abi]
targets = []                # empty = auto-discover all shared libraries (.so)
ignore_symbols = []         # glob patterns (mangled or demangled) excluded from ABI diff
fail_on_added = false       # true = treat newly added exported symbols as breaking
use_abidiff = true          # also run abidiff (libabigail) when installed

[build_time]
top = 15                    # slowest TUs, heaviest headers, and heaviest templates to report
max_delta_pct = 15.0        # maximum allowed total compile-time growth (%) in --base comparison
# max_delta_ms = 5000       # optional maximum allowed total compile-time growth (ms) in --base
# max_total_ms = 60000      # optional absolute ceiling for total TU compile time (ms)
# max_tu_ms = 10000         # optional absolute ceiling for any single translation unit (ms)

[mem]
tests = []                  # empty = profile all discovered CTest tests
ctest_args = []             # extra arguments passed to ctest --show-only=json-v1
test_timeout_s = 300        # per-test timeout in seconds
top_sites = 10              # top allocation sites reported per test
max_peak_delta_pct = 10.0   # maximum allowed peak heap growth (%) in --base comparison
# max_peak_delta_bytes = 65536 # optional maximum allowed peak heap growth (bytes) in --base
# max_total_delta_pct = 20.0   # optional maximum allowed total allocated bytes growth (%)
# max_allocs_delta_pct = 20.0  # optional maximum allowed allocation count growth (%)
# max_peak_bytes = 1048576     # optional absolute ceiling for peak heap bytes per test
# max_total_bytes = 4194304    # optional absolute ceiling for total allocated bytes per test
# max_allocs = 10000           # optional absolute ceiling for allocation count per test

[check]
stages = ["static", "dynamic"] # also supports "size", "abi", "build-time", "bench"
fail_fast = false              # stop after the first failing or erroring stage

# [remotes.rpi4]            # named SSH target for `temper doctor --remote` / `temper bench --remote`
# host = "pi@192.168.1.42"  # SSH destination or ~/.ssh/config alias
# toolchain_file = "cmake/aarch64.cmake"
# preset = ""               # optional CMake preset overriding [project].preset
# cmake_args = []           # extra CMake args appended to [project].cmake_args
# remote_dir = "/tmp/temper"
# cpu = 3                   # optional CPU pin overriding [bench].cpu
# stage_files = []          # optional extra files/dirs staged next to benchmarks
# ssh_options = []          # optional extra -o SSH options (e.g. "Port=2222")
```

## Baseline workflow

1. Generate the baseline on a known-good commit: `temper static --update-baseline`.
2. Commit `.temper/baseline.json`.
3. Subsequent `temper static` runs ignore baselined fingerprints and fail only on new findings at
   or above `fail_on`.

## Exit codes

| Code | Meaning |
|---|---|
| `0` | Pass (no gating findings, regressions, or coverage failures) |
| `1` | Gate failed (new static/dynamic findings, coverage below threshold, or benchmark regression) |
| `2` | Usage or configuration error (bad CLI flags, missing `CMakeLists.txt`, invalid `temper.toml`) |
| `3` | Environment, tool, or build error (missing tool, CMake failure, missing flags, analyzer crash) |
| `130` | Interrupted by `SIGINT` after cleaning up child processes and temporary worktrees |
| `143` | Terminated by `SIGTERM` after cleaning up child processes and temporary worktrees |

## GitHub Actions example

```yaml
name: temper
on: [push, pull_request]
jobs:
  check:
    runs-on: ubuntu-latest
    container:
      image: temper:latest
      options: --security-opt seccomp=unconfined
    steps:
      - uses: actions/checkout@v4
      - run: temper doctor
      - run: temper static
      - run: temper dynamic --profiles asan-ubsan,tsan,coverage
```

When `GITHUB_STEP_SUMMARY` is set, `temper` appends `report.md` to it automatically.

## Known limits

- Coverage supports GCC (`--coverage` + `gcov`) and Clang (`-fprofile-instr-generate` +
  `llvm-profdata` + `llvm-cov`); other compilers skip the coverage profile.
- External `command` benchmark targets are local-only (not supported with `--remote`).
- Fuzzing, Bazel/Meson, HTML reports, and LLM triage are out of scope.
- MSan on complex C++ standard-library calls requires an MSan-instrumented `libc++` (passed via
  `project.cmake_args`) to avoid false positives.
- Benchmarks inside containers or shared VMs can still be noisy despite alternating rounds and
  Mann-Whitney U filtering.
