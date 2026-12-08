# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible

#include "lib-push-setup.t"

Push single empty commit
  $ sl up -q "min(all())"
  $ echo 1 > 1 && sl add 1 && sl ci -m 1
  $ sl revert -r .^ 1
  $ sl commit --amend
  $ sl show
  commit:      6be0d6e308ce
  user:        test
  date:        Thu Jan 01 00:00:00 1970 +0000
  description:
  1
  
  
  



  $ sl push -r . --to main
  pushing rev 6be0d6e308ce to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 0 trees for upload
  edenapi: uploaded 1 changeset
  pushrebasing stack (20ca2a4749a4, 6be0d6e308ce] (1 commit) to remote bookmark main
  2 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to 8523ebae9c7b

Push empty and non-empty commit in a stack
  $ sl up -q "min(all())"
  $ echo 1 > 1 && sl add 1 && sl ci -m 1
  $ echo 2 > 2 && sl add 2 && sl ci -m 2
  $ sl revert -r .^ 2
  $ sl commit --amend
  $ sl push -r . --to main
  pushing rev e7ecf1de70fd to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 2 commits for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 2 changesets
  pushrebasing stack (20ca2a4749a4, e7ecf1de70fd] (2 commits) to remote bookmark main
  2 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to 2f4070d136e3

Push stack of empty commits
  $ sl up -q main
  $ echo 1 > 11 && sl add 11 && sl ci -m emptystack1
  $ sl revert -r .^ 11
  $ sl commit --amend
  $ echo 1 > 111 && sl add 111 && sl ci -m emptystack2
  $ sl revert -r .^ 111
  $ sl commit --amend
  $ sl push -r . --to main
  pushing rev bec6b3705d41 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 2 commits for upload
  edenapi: queue 0 files for upload
  edenapi: queue 0 trees for upload
  edenapi: uploaded 2 changesets
  pushrebasing stack (2f4070d136e3, bec6b3705d41] (2 commits) to remote bookmark main
  0 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to bec6b3705d41
