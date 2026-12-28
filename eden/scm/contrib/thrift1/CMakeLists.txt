# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

cmake_minimum_required(VERSION 3.24)
project(sapling_thrift1 LANGUAGES CXX)

# Without the C++ runtime, fbthrift doesn't pull in folly to fetch fmt.
find_package(fmt 9 CONFIG QUIET)
if(NOT TARGET fmt::fmt)
  include("${FBTHRIFT}/tool/fbcode_builder/CMake/FBFetchFromManifest.cmake")
  fb_fetch_from_manifest(fmt fmt)
endif()

set(THRIFT_CPP OFF)
add_subdirectory("${FBTHRIFT}" fbthrift)
