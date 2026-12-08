# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible

  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo repo --hg
  created repo repo (id 1)
  $ monolode config set -R repo repo_config.pushrebase.rewritedates=false
  set repo_config.pushrebase.rewritedates in the RepoSpec for repo

Create a commit with a long path and file name
  $ LONG_PATH='very/long/path/one/two/three/four/five/six/seven/eight/nine/ten/eleven/twelve/thirteen/fourteen/fifteen/sixteen/seventeen/eighteen/nineteen/twenty/@special@/ONE/TWO/THREE/FOUR/FIVE/SIX/SEVEN/EIGHT/NINE/TEN/ELEVEN/TWELVE/THIRTEEN/FOURTEEN/FIFTEEN/SIXTEEN'
  $ LONG_FILENAME='very_long_filename_to_test_Mononoke_can_handle_both_long_paths_and_file_names_This_path_name_will_have_two_hundred_and_fifty_three_characters_in_order_to_fully_test_the_limits_of_what_Mononoke_can_handle_and_to_ensure_we_dont_introduce_unexpected_limits'
  $ testtool_drawdag -R repo --no-default-files --derive-all <<EOF
  > A
  > # bookmark: A main
  > # message: A long
  > # modify: A "$LONG_PATH/$LONG_FILENAME" "content"
  > EOF
  A=7597083f87f7a184567da47f40aca6c27fce394a39f58f94a36caf65715cbb4c

  $ monolode start slapi
  slapi server is up at * (pid *) (glob)

Clone the repo and check that Sapling can read the file
  $ sl clone -q mono:repo repo
  $ cd repo
  $ sl log
  commit:      41c590dc2a01
  bookmark:    remote/main
  hoistedname: main
  user:        author
  date:        Thu Jan 01 00:00:00 1970 +0000
  summary:     long
  

  $ cat "$LONG_PATH/$LONG_FILENAME"
  content (no-eol)

Push a 10 MiB file at another long path
  $ mkdir -p "${LONG_PATH}2"
  $ dd if=/dev/zero of="${LONG_PATH}2/${LONG_FILENAME}2" bs=1048576 count=10
  $ sl add "${LONG_PATH}2/${LONG_FILENAME}2"
  $ sl ci -mlong2
  $ sl log
  commit:      bddcd6316ae7
  user:        test
  date:        Thu Jan 01 00:00:00 1970 +0000
  summary:     long2
  
  commit:      41c590dc2a01
  bookmark:    remote/main
  hoistedname: main
  user:        author
  date:        Thu Jan 01 00:00:00 1970 +0000
  summary:     long
  
  $ sl push --to main
  pushing rev bddcd6316ae7 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 41 trees for upload
  edenapi: uploaded 41 trees
  edenapi: uploaded 1 changeset
  pushrebasing stack (41c590dc2a01, bddcd6316ae7] (1 commit) to remote bookmark main
  0 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to bddcd6316ae7

Check a new clone has it
  $ cd $TESTTMP
  $ sl clone -q mono:repo repo-hg2
  $ cd repo-hg2
  $ wc -c "${LONG_PATH}2/${LONG_FILENAME}2"
  10485760

