# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

  $ . "${TEST_FIXTURES}/library.sh"

setup configuration: new_repo has no master_bookmark yet, like a repo that has
had no commit
  $ export CACHE_WARMUP_BOOKMARK="master_bookmark"
  $ setup_common_config
  $ REPOID=1 REPONAME=new_repo setup_common_config
  $ cd $TESTTMP

setup repo
  $ quiet testtool_drawdag -R repo << EOF
  > A
  > # bookmark: A master_bookmark
  > EOF

start mononoke: repo is warmed up, and new_repo's warmup is skipped instead of
stopping the server from starting

  $ start_and_wait_for_mononoke_server
  $ wait_for_mononoke_cache_warmup
  $ grep -o 'Skipping cache warmup of repo new_repo: bookmark master_bookmark does not exist' "$TESTTMP/mononoke.out"
  Skipping cache warmup of repo new_repo: bookmark master_bookmark does not exist
