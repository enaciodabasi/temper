# Dogfood record: `sa_tool`

Date: 2026-12-02  
Target: `/home/naci/projects/personal/sa_tool` (C++23 CMake project, mounted read-only at `/src:ro`, output at `/out`)  
Image: `temper:latest` (LLVM 23.1.6, GCC 15.2.0, CMake 4.5.1, Ninja 1.13.2, cppcheck 2.22.0)

## Dependency setup

In the stock `temper:latest` image, `temper doctor` succeeded (`exit 0`, `0.62s`), while `static`,
`dynamic`, and `bench` failed at CMake configure (`exit 3`, `0.91–1.57s`) because `sa_tool`'s
third-party libraries (`CURL`, `Eigen3`, `SQLite3`, `Boost`, `GTest`) are not preinstalled in the
base image and no local `vcpkg.cmake` checkout was present on the host.

To exercise all four subcommands end to end without modifying `sa_tool` or `temper`'s `Dockerfile`,
an ephemeral layer on top of `temper:latest` installed the six Ubuntu dev packages
(`libcurl4-openssl-dev`, `libeigen3-dev`, `libsqlite3-dev`, `libboost-json-dev`,
`libboost-program-options-dev`, `libgtest-dev`).

## Results

| Subcommand | Exit code | Counts / result | Wall time |
|---|---:|---|---:|
| `temper doctor` | `0` | C++23 detected (`compile_commands.json`), Ninja, all tools `ok` | `0.59s` |
| `temper static` | `3` | `157` findings (`0` error, `104` warning, `53` note; `157` new), `13` tool errors | `105.19s` |
| `temper dynamic --profiles asan-ubsan,tsan,coverage` | `0` | `0` findings, `0` tool errors; line coverage `81.78%` (`8980/10981`), function coverage `91.11%` (`461/506`) | `216.81s` |
| `temper bench` | `0` | `0` benchmarks (no Google Benchmark targets; passed with note + noise warnings) | `43.80s` |

## Observations

- `static` exited `3` because `cppcheck` reported `syntax error` on 13 C++23 test files; per R19,
  `temper` completed the remaining units, wrote all 157 findings and 13 `tool_errors` to
  `report.json`/`report.md`, and returned exit code `3`.
- `dynamic` built and ran `sa_tool`'s full test suite cleanly under ASan/UBSan, TSan, and LLVM
  coverage with zero sanitizer defects.
- `bench` built the `Release` profile, detected no Google Benchmark executables via the CMake File
  API, logged the expected CPU noise warnings inside Docker, and exited `0`.
- `temper:latest` has no `ENTRYPOINT`, so Docker invocations pass `temper` as the command
  (`docker run ... temper temper -C /src --out /out ...`); documented accordingly in `README.md`.
