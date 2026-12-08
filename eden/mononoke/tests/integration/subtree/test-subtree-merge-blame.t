# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible

  $ setconfig subtree.min-path-depth=1
  $ setconfig subtree.use-prod-subtree-key=True
  $ setconfig experimental.edenapi-blame=True
  $ enable amend
  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo repo --hg
  created repo repo (id 1)
  $ monolode config set -R repo repo_config.pushrebase.rewritedates=false
  set repo_config.pushrebase.rewritedates in the RepoSpec for repo

  $ testtool_drawdag -R repo --derive-all --no-default-files << EOF
  > A-B
  > # modify: A foo/file1 "aaa\nbbb\nccc\n"
  > # modify: B other "1\n"
  > # bookmark: B main
  > EOF
  A=5fd0cad9f3006528cffc46cb5a228c1ef9186787d769a355de1b7ee953e0ceca
  B=5791bd68efe5abf5ffd2637517895f5d6a672b077349b4996898d82de18a1834

  $ monolode start slapi
  slapi server is up at * (pid *) (glob)
  $ sl clone -q mono:repo repo
  $ cd repo

  $ sl subtree copy -r .^ --from-path foo --to-path bar
  copying foo to bar
  $ cat > bar/file1 <<EOF
  > aaa
  > mmm
  > nnn
  > ccc
  > EOF
  $ sl amend
  $ echo 2 >> other
  $ sl commit -qm "other 2"
  $ sl push -r . --to main
  pushing rev aa7c579b9d86 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 2 commits for upload
  edenapi: queue 2 files for upload
  edenapi: uploaded 2 files
  edenapi: queue 3 trees for upload
  edenapi: uploaded 3 trees
  edenapi: uploaded 2 changesets
  pushrebasing stack (e060a821ce0c, aa7c579b9d86] (2 commits) to remote bookmark main
  0 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to aa7c579b9d86

  $ sl subtree copy -r .^ --from-path bar --to-path baz
  copying bar to baz
  $ cat > baz/file1 <<EOF
  > aaa
  > mmm
  > ooo
  > ccc
  > EOF
  $ sl amend
  $ echo 3 >> other
  $ sl commit -qm "other 3"
  $ cat > baz/file1 <<EOF
  > aaa
  > mmm
  > xxx
  > ooo
  > ccc
  > EOF
  $ sl commit -qm "X"
  $ echo 4 >> other
  $ sl commit -qm "other 4"
  $ sl push -r . --to main
  pushing rev 15f170643897 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 4 commits for upload
  edenapi: queue 4 files for upload
  edenapi: uploaded 4 files
  edenapi: queue 6 trees for upload
  edenapi: uploaded 6 trees
  edenapi: uploaded 4 changesets
  pushrebasing stack (aa7c579b9d86, 15f170643897] (4 commits) to remote bookmark main
  0 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to 15f170643897
  $ sl log -G -T '{node|short} {desc}\n'
  @  15f170643897 other 4
  │
  o  62edd74cba5e X
  │
  o  e544a4043c11 other 3
  │
  o  4f70903af235 Subtree copy from e014daf07274e66064fc09aa2bb46ed16b175323
  │  - Copied path bar to baz
  o  aa7c579b9d86 other 2
  │
  o  e014daf07274 Subtree copy from 8cdb209b9dcde94c52dfb9a4d2f003d4198a17cf
  │  - Copied path foo to bar
  o  e060a821ce0c B
  │
  o  8cdb209b9dcd A

Create a complex merge that includes lines that were copied from a path that is not in the destination history.
  $ sl subtree merge -r .^ --from-path baz --to-path foo
  searching for merge base ...
  found the last subtree copy commit e014daf07274
  merge base: 8cdb209b9dcd
  1 files updated, 0 files merged, 0 files removed, 0 files unresolved
  (subtree merge, don't forget to commit)
  $ sl diff
  diff -r 15f170643897 foo/file1
  --- a/foo/file1	Thu Jan 01 00:00:00 1970 +0000
  +++ b/foo/file1	Thu Jan 01 00:00:00 1970 +0000
  @@ -1,3 +1,5 @@
   aaa
  -bbb
  +mmm
  +xxx
  +ooo
   ccc
  $ cat > foo/file1 <<EOF
  > aaa
  > ppp
  > xxx
  > ooo
  > ccc
  > EOF
  $ sl commit
  $ sl push -r . --to main
  pushing rev 833b61b557d7 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 2 trees for upload
  edenapi: uploaded 2 trees
  edenapi: uploaded 1 changeset
  pushrebasing stack (15f170643897, 833b61b557d7] (1 commit) to remote bookmark main
  0 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to 833b61b557d7
  $ merge=$(sl whereami)

  $ admin derived-data -R repo derive -T blame -i $merge
