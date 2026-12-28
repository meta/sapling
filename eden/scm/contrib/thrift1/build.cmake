# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

cmake_minimum_required(VERSION 3.24)

# Concurrent builds share this directory, and --fresh removes CMake's state.
file(LOCK "${BUILD_DIR}.lock")
set(thrift "${BUILD_DIR}/bin/${COMPILER}")
if(EXISTS "${thrift}")
  return()
endif()

# --fresh keeps the fmt download's own cache, which fails if the generator changed.
file(REMOVE_RECURSE "${BUILD_DIR}/_deps/fmt-subbuild")
execute_process(
  COMMAND "${CMAKE_COMMAND}" --fresh -S "${CMAKE_CURRENT_LIST_DIR}" -B "${BUILD_DIR}"
          -G "${GENERATOR}" -DCMAKE_BUILD_TYPE=Release "-DFBTHRIFT=${FBTHRIFT}"
  COMMAND_ERROR_IS_FATAL ANY
)
execute_process(
  COMMAND "${CMAKE_COMMAND}" --build "${BUILD_DIR}" --target thrift
  COMMAND_ERROR_IS_FATAL ANY
)

# build.py can use the cached compiler without taking the lock once linked.
file(MAKE_DIRECTORY "${BUILD_DIR}/bin")
file(RENAME "${BUILD_DIR}/fbthrift/bin/${COMPILER}" "${thrift}")
