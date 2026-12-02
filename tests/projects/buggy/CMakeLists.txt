# Known defects that the analyzers and sanitizers must report (R12, R19, R21).
cmake_minimum_required(VERSION 3.20)
project(buggy LANGUAGES CXX)
set(CMAKE_CXX_STANDARD 23)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
add_library(buggy null.cpp uninit.cpp)
# A GCC-only flag that clang rejects: the clang-family compile database must drop it (R13).
target_compile_options(buggy PRIVATE $<$<CXX_COMPILER_ID:GNU>:-fconcepts-diagnostics-depth=2>)

# Runtime defects, each in its own test, for the sanitizer profiles (R21, R22). The faulty
# operations happen across translation units, so per-unit static analysis does not see them.
enable_testing()
find_package(Threads REQUIRED)
add_library(helpers STATIC helpers.cpp)
foreach(name use_after_free overflow race)
    add_executable(${name}_test ${name}_test.cpp)
    target_link_libraries(${name}_test PRIVATE helpers Threads::Threads)
    add_test(NAME ${name} COMMAND ${name}_test)
endforeach()
# A failing test without a sanitizer report: a test-failure finding (R22).
add_test(NAME plain_failure COMMAND ${CMAKE_COMMAND} -E false)
