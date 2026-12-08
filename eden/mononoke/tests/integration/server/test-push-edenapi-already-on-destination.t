# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible

A pushrebase over SLAPI of a stack whose bottom commit's change is already on
the destination. The server's pushrebase does not leave such a commit out: it
reports a conflict, or, with merge resolution, lands it with no changes. Either
way the client's warnings about commits the server did not land stay quiet.

#include "lib-push-setup.t"

Master gets shared.txt:
  $ sl up -q main
  $ echo shared > shared.txt
  $ sl ci -Aqm "server: add shared.txt"
  $ sl push -q -r . --to main

A stack based before it: X adds the same shared.txt, and Y adds y.txt.
  $ sl up -q .~1
  $ echo shared > shared.txt
  $ sl ci -Aqm X
  $ echo y > y.txt
  $ sl ci -Aqm Y

The push is rejected with a conflict on shared.txt:
  $ sl push -r . --to main
  pushing rev * to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main (glob)
  edenapi: queue 2 commits for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 2 changesets
  pushrebasing stack (*, *] (2 commits) to remote bookmark main (glob)
  abort: Server error: Conflicts while pushrebasing: [PushrebaseConflict { left: MPath("shared.txt"), right: MPath("shared.txt") }]
  [255]

With merge resolution, X lands with no changes and Y on top of it. The server
returns both, so the client warns about neither:
  $ sl push -r . --to main --pushvars MERGE_RESOLUTION_OVERRIDE=true
  pushing rev * to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main (glob)
  pushrebasing stack (*, *] (2 commits) to remote bookmark main (glob)
  0 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to * (glob)
  $ sl log -r 'main~2::main' -T '{desc}: {files}\n'
  server: add shared.txt: shared.txt
  X: 
  Y: y.txt
