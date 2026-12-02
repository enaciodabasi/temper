cmake_minimum_required(VERSION 3.24)
project(bench_fixture CXX)

include(FetchContent)
set(BENCHMARK_ENABLE_TESTING OFF CACHE BOOL "" FORCE)
set(BENCHMARK_ENABLE_INSTALL OFF CACHE BOOL "" FORCE)
set(BENCHMARK_ENABLE_WERROR OFF CACHE BOOL "" FORCE)
FetchContent_Declare(benchmark
  URL https://github.com/google/benchmark/archive/refs/tags/v1.10.0.tar.gz
  URL_HASH SHA256=acc5c7c0fbed855c4aaa2d7c3c36fb82b0c15c28f4e151e3f679c2fc0aa404af)
FetchContent_MakeAvailable(benchmark)

add_executable(sum_bench sum_bench.cpp)
target_link_libraries(sum_bench PRIVATE benchmark::benchmark_main)

# Not a benchmark: discovery must not run it.
add_executable(tool tool.cpp)
