# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#require jq
#debugruntest-compatible

#include "lib-hook-repo.t"

  $ cat > block_files.json <<EOF
  > {
  >   "block_patterns": [
  >     "^buck-out/",
  >     "/buck-out/",
  >     "DO_NOT_COMMIT_THIS_FILE_OR_YOU_WILL_BE_FIRED",
  >     "^owners$",
  >     "^OWNERS$",
  >     ".*/owners$",
  >     ".*/OWNERS$",
  >     "/\\\\.git/",
  >     "^\\\\.git/",
  >     ".*/\\\\.watchmanconfig$",
  >     "^arvr-legacy/",
  >     "^\\\\.ovrsource-rest/",
  >     "^\\\\.fbsource-rest/",
  >     "^fbcode/_bin/",
  >     "^fbandroid/fbandroid/",
  >     "^fbcode/fbcode/",
  >     "^fbobjc/fbobjc/",
  >     "^xplat/xplat/",
  >     "^xplat/fbandroid/",
  >     "^xplat/fbcode/",
  >     "^xplat/fbobjc/",
  >     "^fbcode/experimental",
  >     "^fbcode/tupperware/config/experimental",
  >     "^fbandroid/experimental",
  >     "^fbobjc/Users",
  >     "^xplat/experimental"
  >   ]
  > }
  > EOF
  $ monolode config set -R repo \
  >   'repo_config.hook_definitions={
  >     "block_files": {
  >       "options_json": '"$(jq tojson block_files.json)"',
  >       "bypasses": [{"pushvar": "TEST_BYPASS=true"}, {"commit_message": "@bypass_block_files"}]
  >     }
  >   }' \
  >   'repo_config.bookmark_rules={"main": {"includes": [{"name": "main"}], "hooks": {"block_files": true}}}' \
  >   "repo_config.scuba_table_hooks=file://$TESTTMP/hooks-scuba.json"
  set repo_config.hook_definitions in the RepoSpec for repo
  set repo_config.bookmark_rules in the RepoSpec for repo
  set repo_config.scuba_table_hooks in the RepoSpec for repo

#include "lib-hook-client.t"

An ordinary file is accepted.
  $ sl up -q "min(all())"
  $ echo "good" > good_file.txt
  $ sl ci -Aqm negative
  $ sl push -r . --to main
  pushing rev 02f7f604f5e4 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, 02f7f604f5e4] (1 commit) to remote bookmark main
  2 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to 0d2cd7d0acba

So is this path, although it looks like the blocked ones.
  $ sl up -q "min(all())"
  $ mkdir -p test-buck-out/buck-out-test/
  $ echo "good" > test-buck-out/buck-out-test/buck-out
  $ sl ci -Aqm negative
  $ sl push -r . --to main
  pushing rev 59a1697a67a1 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 3 trees for upload
  edenapi: uploaded 3 trees
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, 59a1697a67a1] (1 commit) to remote bookmark main
  3 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to d02143372c75

A buck-out directory is not allowed in the root,
  $ sl up -q "min(all())"
  $ mkdir -p buck-out/
  $ echo "bad" > buck-out/file
  $ sl ci -Aqm failure
  $ sl push -r . --to main
  pushing rev 2e29df6a828d to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 2 trees for upload
  edenapi: uploaded 2 trees
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, 2e29df6a828d] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    block_files for 07fdae733c5f604571b85a022e9140d16c7c5452e28e1018b55048a741c4e99c: Blocked filename 'buck-out/file' matched block pattern '^buck-out/'. This path is protected and your change must not modify it. To fix this, revert your changes to 'buck-out/file' so that it no longer appears in your diff, then re-submit.
  [255]

nor in any subdirectory.
  $ sl up -q "min(all())"
  $ mkdir -p dir/buck-out
  $ echo "bad" > dir/buck-out/file
  $ sl ci -Aqm failure
  $ sl push -r . --to main
  pushing rev c2eff965c3d8 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 2 trees for upload
  edenapi: uploaded 2 trees
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, c2eff965c3d8] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    block_files for 2121b48e8d5ac3094842416b14ec0785f8f65f2c48a99cf581694da4af09c6eb: Blocked filename 'dir/buck-out/file' matched block pattern '/buck-out/'. This path is protected and your change must not modify it. To fix this, revert your changes to 'dir/buck-out/file' so that it no longer appears in your diff, then re-submit.
  [255]

A file named DO_NOT_COMMIT_THIS_FILE_OR_YOU_WILL_BE_FIRED is blocked.
  $ sl up -q "min(all())"
  $ echo "bad" > important_DO_NOT_COMMIT_THIS_FILE_OR_YOU_WILL_BE_FIRED.txt
  $ sl ci -Aqm failure
  $ sl push -r . --to main
  pushing rev 21ab636d0b9f to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, 21ab636d0b9f] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    block_files for cfaababef2e331b17024f75fa51355f6463f0cda7c77b8f7c2227627471eda32: Blocked filename 'important_DO_NOT_COMMIT_THIS_FILE_OR_YOU_WILL_BE_FIRED.txt' matched block pattern 'DO_NOT_COMMIT_THIS_FILE_OR_YOU_WILL_BE_FIRED'. This path is protected and your change must not modify it. To fix this, revert your changes to 'important_DO_NOT_COMMIT_THIS_FILE_OR_YOU_WILL_BE_FIRED.txt' so that it no longer appears in your diff, then re-submit.
  [255]

Old fbmake leftovers cannot be committed.
  $ sl up -q "min(all())"
  $ mkdir -p fbcode/_bin
  $ echo "bad" > fbcode/_bin/file
  $ sl ci -Aqm failure
  $ sl push -r . --to main
  pushing rev 1c764df4be5b to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 2 trees for upload
  edenapi: uploaded 2 trees
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, 1c764df4be5b] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    block_files for 5db432f45029befca59c2ccebcbd379793724a22c20fa08d2a8cbba496020fec: Blocked filename 'fbcode/_bin/file' matched block pattern '^fbcode/_bin/'. This path is protected and your change must not modify it. To fix this, revert your changes to 'fbcode/_bin/file' so that it no longer appears in your diff, then re-submit.
  [255]

Project directories cannot be nested in themselves.
  $ sl up -q "min(all())"
  $ for path in fbandroid/fbandroid fbcode/fbcode fbobjc/fbobjc xplat/xplat; do
  > mkdir -p $path
  > echo fail > $path/files
  > done
  $ sl ci -Aqm failure
  $ sl push -r . --to main 2>&1 | grep 'block_files for' | sort
    block_files for 3afe67c6abed480c393258a50ac7009af070b94be780d523370233aee3284767: Blocked filename 'fbandroid/fbandroid/files' matched block pattern '^fbandroid/fbandroid/'. This path is protected and your change must not modify it. To fix this, revert your changes to 'fbandroid/fbandroid/files' so that it no longer appears in your diff, then re-submit.
    block_files for 3afe67c6abed480c393258a50ac7009af070b94be780d523370233aee3284767: Blocked filename 'fbcode/fbcode/files' matched block pattern '^fbcode/fbcode/'. This path is protected and your change must not modify it. To fix this, revert your changes to 'fbcode/fbcode/files' so that it no longer appears in your diff, then re-submit.
    block_files for 3afe67c6abed480c393258a50ac7009af070b94be780d523370233aee3284767: Blocked filename 'fbobjc/fbobjc/files' matched block pattern '^fbobjc/fbobjc/'. This path is protected and your change must not modify it. To fix this, revert your changes to 'fbobjc/fbobjc/files' so that it no longer appears in your diff, then re-submit.
    block_files for 3afe67c6abed480c393258a50ac7009af070b94be780d523370233aee3284767: Blocked filename 'xplat/xplat/files' matched block pattern '^xplat/xplat/'. This path is protected and your change must not modify it. To fix this, revert your changes to 'xplat/xplat/files' so that it no longer appears in your diff, then re-submit.

Nor can project directories go under xplat.
  $ sl up -q "min(all())"
  $ for path in xplat/fbandroid xplat/fbcode xplat/fbobjc; do
  > mkdir -p $path
  > echo fail > $path/files
  > done
  $ sl ci -Aqm failure
  $ sl push -r . --to main 2>&1 | grep 'block_files for' | sort
    block_files for da93fb18a3b5da19e065f83604d3bb2aa65d77f972016901323714c22c1cb881: Blocked filename 'xplat/fbandroid/files' matched block pattern '^xplat/fbandroid/'. This path is protected and your change must not modify it. To fix this, revert your changes to 'xplat/fbandroid/files' so that it no longer appears in your diff, then re-submit.
    block_files for da93fb18a3b5da19e065f83604d3bb2aa65d77f972016901323714c22c1cb881: Blocked filename 'xplat/fbcode/files' matched block pattern '^xplat/fbcode/'. This path is protected and your change must not modify it. To fix this, revert your changes to 'xplat/fbcode/files' so that it no longer appears in your diff, then re-submit.
    block_files for da93fb18a3b5da19e065f83604d3bb2aa65d77f972016901323714c22c1cb881: Blocked filename 'xplat/fbobjc/files' matched block pattern '^xplat/fbobjc/'. This path is protected and your change must not modify it. To fix this, revert your changes to 'xplat/fbobjc/files' so that it no longer appears in your diff, then re-submit.

Owners files are disallowed
  $ sl up -C -q "min(all())"
  $ echo 1 > OWNERS
  $ echo 1 > good
  $ sl add good OWNERS
  $ sl ci -m 'owners'
  $ sl push -r . --to main
  pushing rev 4fb5a8e3ae8f to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 2 files for upload
  edenapi: uploaded 2 files
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, 4fb5a8e3ae8f] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    block_files for 0d788d06bdd211e14c7d135695ba063f1560c1f3794d35ab0babf8fedcbf3c54: Blocked filename 'OWNERS' matched block pattern '^OWNERS$'. This path is protected and your change must not modify it. To fix this, revert your changes to 'OWNERS' so that it no longer appears in your diff, then re-submit.
  [255]

Owners files are disallowed
  $ sl up -C -q "min(all())"
  $ echo 1 > owners
  $ sl addremove
  adding owners
  $ sl ci -m 'owners'
  $ sl push -r . --to main
  pushing rev 99177114cd07 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, 99177114cd07] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    block_files for 14f03330230e7e9889dbea929142860290eb32fa18d224748eebb8da8eee76bf: Blocked filename 'owners' matched block pattern '^owners$'. This path is protected and your change must not modify it. To fix this, revert your changes to 'owners' so that it no longer appears in your diff, then re-submit.
  [255]

Owners files are disallowed
  $ sl up -C -q "min(all())"
  $ mkdir dir
  $ echo 1 > dir/owners
  $ sl addremove
  adding dir/owners
  $ sl ci -m 'owners'
  $ sl push -r . --to main
  pushing rev b742a1aa7e76 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 2 trees for upload
  edenapi: uploaded 2 trees
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, b742a1aa7e76] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    block_files for 88761a1cb2067fdbf5332ff3e68871243139b57644b5eb421e44a8baca57a2d1: Blocked filename 'dir/owners' matched block pattern '.*/owners$'. This path is protected and your change must not modify it. To fix this, revert your changes to 'dir/owners' so that it no longer appears in your diff, then re-submit.
  [255]

A file with owners inside its name is fine.
  $ sl up -C -q "min(all())"
  $ mkdir dir
  $ echo 1 > dir/myowners
  $ echo 1 > dir/ownersmine
  $ echo 1 > ownersmine
  $ echo 1 > myowners
  $ sl -q addremove
  $ sl ci -m 'owners'
  $ sl push -r . --to main
  pushing rev eb744398fce9 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 2 trees for upload
  edenapi: uploaded 2 trees
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, eb744398fce9] (1 commit) to remote bookmark main
  4 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to eb446c2b7be8

A .git directory cannot be committed (testtool_drawdag makes the commit, as Sapling rejects .git paths),
  $ testtool_drawdag -R repo --no-default-files --print-hg-hashes <<EOF
  > BASE-D
  > # exists: BASE $C
  > # modify: D "dir/.git/HEAD" "bad"
  > EOF
  BASE=0a489c6e2d2c0f6ce003227d417750ef20fe4afb
  D=231ced099ff00c5626515528ee5c35c8163f1c7d

  $ sl pull -q -r $D
  $ sl push -r $D --to main
  pushing rev 231ced099ff0 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  pushrebasing stack (0a489c6e2d2c, 231ced099ff0] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    block_files for f9907ad84e192254d99b7c6caa98877dc2510825281c8e930075bfad4218bf56: Blocked filename 'dir/.git/HEAD' matched block pattern '/\.git/'. This path is protected and your change must not modify it. To fix this, revert your changes to 'dir/.git/HEAD' so that it no longer appears in your diff, then re-submit.
  [255]

nor one in the repo root.
  $ testtool_drawdag -R repo --no-default-files --print-hg-hashes <<EOF
  > BASE-E
  > # exists: BASE $C
  > # modify: E ".git/HEAD" "bad"
  > EOF
  BASE=0a489c6e2d2c0f6ce003227d417750ef20fe4afb
  E=196bc4f79b144e081f317f57f28ce7f4aaa0f042

  $ sl pull -q -r $E
  $ sl push -r $E --to main
  pushing rev 196bc4f79b14 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  pushrebasing stack (0a489c6e2d2c, 196bc4f79b14] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    block_files for 3b94be0794eb7d1c0a383d658d6c2c9d4aefe41dc5741468ea7ce0eb740fb4b1: Blocked filename '.git/HEAD' matched block pattern '^\.git/'. This path is protected and your change must not modify it. To fix this, revert your changes to '.git/HEAD' so that it no longer appears in your diff, then re-submit.
  [255]

A directory named something.git is fine.
  $ sl up -C -q "min(all())"
  $ mkdir dir.git
  $ echo 1 > dir.git/woot
  $ sl -q addremove
  $ sl ci -m 'ok'
  $ sl push -r . --to main
  pushing rev e80f6e0538ac to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 2 trees for upload
  edenapi: uploaded 2 trees
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, e80f6e0538ac] (1 commit) to remote bookmark main
  8 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to 0443c396d1bc

The dot in the [.]git pattern is not a wildcard that matches any character.
  $ sl up -C -q "min(all())"
  $ mkdir ogit
  $ echo 1 > ogit/woot
  $ sl -q addremove
  $ sl ci -m 'ok'
  $ sl push -r . --to main
  pushing rev 644cd313ce02 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, 644cd313ce02] (1 commit) to remote bookmark main
  9 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to 964c1a100460

A .watchmanconfig file is allowed in the root, and similar names are not blocked.
  $ sl up -q "min(all())"
  $ echo "{}" > .watchmanconfig
  $ mkdir -p dir
  $ echo "{}" > dir/.watchmanconfignot
  $ echo "{}" > .watchmanconfignot
  $ echo "{}" > dir/_watchmanconfig
  $ echo "{}" > _watchmanconfig
  $ echo "{}" > dir/not.watchmanconfig
  $ echo "{}" > not.watchmanconfig
  $ sl ci -Aqm ok
  $ sl push -r . --to main
  pushing rev c882e4db1af1 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 7 files for upload
  edenapi: uploaded 7 files
  edenapi: queue 2 trees for upload
  edenapi: uploaded 2 trees
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, c882e4db1af1] (1 commit) to remote bookmark main
  10 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to 169cefdfc378

A .watchmanconfig file is not allowed in any subdirectory.
  $ sl up -q "min(all())"
  $ mkdir -p dir
  $ echo "{}" > dir/.watchmanconfig
  $ sl ci -Aqm failure
  $ sl push -r . --to main
  pushing rev d3b5973e930b to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 2 trees for upload
  edenapi: uploaded 2 trees
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, d3b5973e930b] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    block_files for 5ef6846dfb479630f2c607abcb37af01bb291a9d008013f45b10378e4568cc84: Blocked filename 'dir/.watchmanconfig' matched block pattern '.*/\.watchmanconfig$'. This path is protected and your change must not modify it. To fix this, revert your changes to 'dir/.watchmanconfig' so that it no longer appears in your diff, then re-submit.
  [255]

A file that cannot be added can be deleted:
first add it with the bypass string in the commit message,
  $ sl up -q "min(all())"
  $ echo 1 > OWNERS
  $ sl ci -qAm "add OWNERS @bypass_block_files"
  $ sl push -r . --to main 2>&1 | grep 'updated remote bookmark'
  updated remote bookmark main to a92b86104cd8

then delete it without a bypass.
  $ sl up -q remote/main
  $ sl rm OWNERS
  $ sl ci -qm "delete owners"
  $ sl push -r . --to main 2>&1 | grep 'updated remote bookmark'
  updated remote bookmark main to ebd71282cfc2

Changes to experimental directories are blocked.
  $ sl up -q "min(all())"
  $ mkdir -p fbcode/experimental/this_is_a_test
  $ echo "test" > fbcode/experimental/this_is_a_test/file
  $ sl ci -Aqm experimental
  $ sl push -r . --to main
  pushing rev 212a10abff88 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 4 trees for upload
  edenapi: uploaded 4 trees
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, 212a10abff88] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    block_files for 864d1b5a6410d8b5acb29cc99753db3a78595e6c5d15b8319c749021f3eecf8f: Blocked filename 'fbcode/experimental/this_is_a_test/file' matched block pattern '^fbcode/experimental'. This path is protected and your change must not modify it. To fix this, revert your changes to 'fbcode/experimental/this_is_a_test/file' so that it no longer appears in your diff, then re-submit.
  [255]

Deleting from experimental directories is still allowed:
first add an experimental directory with the bypass pushvar,
  $ sl up -q "min(all())"
  $ mkdir -p fbcode/experimental/this_is_a_test
  $ echo "test" > fbcode/experimental/this_is_a_test/file
  $ sl ci -Aqm experimental
  $ sl push -r . --to main --pushvar "TEST_BYPASS=true" 2>&1 | grep 'updated remote bookmark'
  updated remote bookmark main to 9672881b7df8

then delete it without a bypass.
  $ sl up -q remote/main
  $ sl rm fbcode/experimental/this_is_a_test/file
  $ sl ci -qm "delete this_is_a_test"
  $ sl push -r . --to main
  pushing rev c3afe991fb3d to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (9672881b7df8, c3afe991fb3d] (1 commit) to remote bookmark main
  0 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to c3afe991fb3d

Hooks skipped by an unconditional bypass are logged as their own per-hook row,
carrying the hook name, type and bypass reason, with outcome "skipped".
  $ jq < $TESTTMP/hooks-scuba.json -c 'select(.normal.outcome == "skipped") | [.normal.hook, .normal.type, .normal.outcome, .normal.bypass_reason]' | sort
  ["block_files","file","skipped","bypass pushvar: TEST_BYPASS=true"]
  ["block_files","file","skipped","bypass string: @bypass_block_files"]
