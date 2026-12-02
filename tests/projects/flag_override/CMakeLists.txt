# Overwrites CMAKE_CXX_FLAGS, which drops the flags temper injects (R11).
cmake_minimum_required(VERSION 3.20)
project(flag_override LANGUAGES CXX)
set(CMAKE_CXX_FLAGS "-O2")
add_executable(app main.cpp)
