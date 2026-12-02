# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

At Hg manifest retirement stage 2, commits whose root directory is empty push
over EdenApi: Sapling uploads their root tree under the null id.

  $ . "${TEST_FIXTURES}/library.sh"
  $ setup_common_config
  $ cd $TESTTMP

  $ testtool_drawdag -R repo << EOF
  > A
  > # bookmark: A master_bookmark
  > EOF
  A=aa53d24251ff3f54b1b2c29ae02826701b2abeb0079f1bb13b8434b54cd87675

  $ merge_just_knobs <<EOF
  > {"ints": {"scm/mononoke:hgmanifest_retirement_stage": 2}}
  > EOF
  $ start_and_wait_for_mononoke_server

  $ hg clone -q mono:repo repo-push
  $ cd repo-push
  $ setconfig push.edenapi=true

A commit that deletes every file.
  $ hg rm -q A
  $ hg commit -qm "delete everything"
  $ hg push -r . --to master_bookmark
  pushing rev 0fdfeca23980 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark master_bookmark
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (20ca2a4749a4, 0fdfeca23980] (1 commit) to remote bookmark master_bookmark
  0 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark master_bookmark to 0fdfeca23980

An empty first commit.
  $ hg update -q null
  $ hg commit -q --config ui.allowemptycommit=true -m "empty root"
  $ hg push -r . --to empty --create --force
  pushing rev 439804cf22e2 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark empty
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  creating remote bookmark empty

Both commits are in the repo with no files.
  $ cd $TESTTMP
  $ hg clone -q mono:repo repo-check
  $ cd repo-check
  $ hg pull -q -B empty
  $ hg log -r 'remote/master_bookmark + remote/empty' -T '{desc} [{files}]\n'
  delete everything [A]
  empty root []
  $ hg files -r remote/master_bookmark
  [1]
  $ hg files -r remote/empty
  [1]
