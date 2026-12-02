# Known defects that the analyzers and sanitizers must report (R12, R19, R21).
cmake_minimum_required(VERSION 3.20)
project(buggy LANGUAGES CXX)
set(CMAKE_CXX_STANDARD 23)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
add_library(buggy null.cpp uninit.cpp)
# A GCC-only flag that clang rejects: the clang-family compile database must drop it (R13).
target_compile_options(buggy PRIVATE $<$<CXX_COMPILER_ID:GNU>:-fconcepts-diagnostics-depth=2>)
