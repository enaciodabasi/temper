# Testing is enabled but no test is added: temper dynamic must exit 3 (R23).
cmake_minimum_required(VERSION 3.20)
project(no_tests LANGUAGES CXX)
enable_testing()
add_library(lib lib.cpp)
