# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible

#include "lib-push-setup.t"

Push a merge commit
  $ sl up -q "min(all())"
  $ echo 1 > 1 && sl add 1 && sl ci -m 1
  $ sl up -q "min(all())"
  $ echo 2 > 2 && sl add 2 && sl ci -m 2
  $ sl merge -q -r 26f143b427a3 && sl ci -m "merge 1 and 2"
  $ sl log -G -T '{desc} [{phase};{node|short}] {remotenames}'
  @    merge 1 and 2 [draft;540b69c58d33]
  ├─╮
  │ o  2 [draft;d9fe1d08ff73]
  │ │
  o │  1 [draft;26f143b427a3]
  ├─╯
  │ o  C [public;d3b399ca8757] remote/main
  │ │
  │ o  B [public;80521a640a0c]
  ├─╯
  o  A [public;20ca2a4749a4]
  

  $ sl push -r . --to main -q

Pushrebase a commit over the merge
  $ sl up -q "min(all())"
  $ echo 'somefile' > somefile
  $ sl add somefile
  $ sl ci -m 'pushrebase over merge'
  $ sl push -r . --to main -q
  $ sl log -r main
  commit:      a652c7e3bce5
  bookmark:    remote/main
  hoistedname: main
  user:        test
  date:        Thu Jan 01 00:00:00 1970 +0000
  summary:     pushrebase over merge
