# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#require jq
#debugruntest-compatible

  $ export LC_ALL=en_US.UTF-8 LANG=en_US.UTF-8 LANGUAGE=en_US.UTF-8

#include "lib-hook-repo.t"

  $ cat > no_executable_binaries.json <<EOF
  > {
  >   "illegal_executable_binary_message": "Executable file \${filename} can't be committed."
  > }
  > EOF
  $ monolode config set -R repo \
  >   'repo_config.hook_definitions={"no_executable_binaries": {"options_json": '"$(jq tojson no_executable_binaries.json)"'}}' \
  >   'repo_config.bookmark_rules={"main": {"includes": [{"name": "main"}], "hooks": {"no_executable_binaries": true}}}'
  set repo_config.hook_definitions in the RepoSpec for repo
  set repo_config.bookmark_rules in the RepoSpec for repo

#include "lib-hook-client.t"

  $ sl up tip
  0 files updated, 0 files merged, 0 files removed, 0 files unresolved

An ordinary file is accepted.

  $ touch normal_file
  $ sl ci -Aqm 1
  $ sl push -r . --to main
  pushing rev 7361a3d63c19 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (0a489c6e2d2c, 7361a3d63c19] (1 commit) to remote bookmark main
  0 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to 7361a3d63c19

So is an executable script.

  $ sl up -q "min(all())"
  $ touch script.sh
  $ chmod +x script.sh
  $ sl ci -Aqm 1
  $ sl push -r . --to main
  pushing rev d1ebe68695b8 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, d1ebe68695b8] (1 commit) to remote bookmark main
  3 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to 7937403c37f1

An executable binary is rejected.

  $ sl up -q "min(all())"
  >>> open("binary_file.exe", "wb").write(b"\x00\x12\x34\x56\x78\n") and None
  $ chmod +x binary_file.exe
  $ sl ci -Aqm 1
  $ sl push -r . --to main
  pushing rev 0d53386c4469 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, 0d53386c4469] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    no_executable_binaries for 7104bcfe184d402773f9ed6f4a60bb3b1afe24355f2ab9d9246eae91607054a8: Executable file binary_file.exe can't be committed.
  [255]

A binary that is not executable is accepted.

  $ sl up -q "min(all())"
  >>> open("binary_file", "wb").write(b"\x00\x12\x34\x56\x78\n") and None
  $ sl ci -Aqm 1
  $ sl push -r . --to main
  pushing rev bed9f8bb859c to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, bed9f8bb859c] (1 commit) to remote bookmark main
  4 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to cdfc8182b62e


An executable binary in some_dir is rejected.

  $ sl up -q "min(all())"
  $ mkdir some_dir
  >>> open("some_dir/binary_file.exe", "wb").write(b"\x00\x12\x34\x56\x78\n") and None
  $ chmod +x some_dir/binary_file.exe
  $ sl ci -Aqm 1
  $ sl push -r . --to main
  pushing rev 73cc5f390d08 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 2 trees for upload
  edenapi: uploaded 2 trees
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, 73cc5f390d08] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    no_executable_binaries for 558646d1fb7580a37fe2b3f06bceb463f84415125ea4d1a41d228d58eb49ee89: Executable file some_dir/binary_file.exe can't be committed.
  [255]

Allow-list the `some_dir` path; `--wait` returns once the server has loaded it
config.
  $ cat > no_executable_binaries.json <<EOF
  > {
  >   "illegal_executable_binary_message": "Executable file \${filename} can't be committed.",
  >   "allow_list_paths": ["some_dir"],
  >   "allow_list_files": [["560a153deec1d4cda8481e96756e53c466f3c8eb2dabaf93f9e167c986bb77c4",3]]
  > }
  > EOF
  $ monolode config set -R repo 'repo_config.hook_definitions.no_executable_binaries.options_json='"$(jq tojson no_executable_binaries.json)" --wait
  set repo_config.hook_definitions.no_executable_binaries.options_json in the RepoSpec for repo
  slapi: reloaded config

Now it is accepted.

  $ sl push -r . --to main
  pushing rev 73cc5f390d08 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  pushrebasing stack (623cdcdd7586, 73cc5f390d08] (1 commit) to remote bookmark main
  5 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to d2d5b58cd5ad


An executable binary allow-listed by its SHA-256 and size is accepted on any path.
  $ sl up -q "min(all())"
  >>> open("foo", "wb").write(b"\x00\x8d\x5f") and None
  $ chmod +x foo
  $ sl ci -Aqm 2
  $ sl push -r . --to main
  pushing rev fcc043da1ba7 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 2 files for upload
  edenapi: uploaded 2 files
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, fcc043da1ba7] (1 commit) to remote bookmark main
  6 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to 9a882b8d9337
