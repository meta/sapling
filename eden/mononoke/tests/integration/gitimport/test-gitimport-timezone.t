# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible
#require git

#include "lib-gitimport.t"
  $ monolode create-repo repo --hg
  created repo repo (id 1)
  $ GIT_REPO="${TESTTMP}/repo-git"
  $ HG_REPO="${TESTTMP}/repo"

# Setup git repository
  $ mkdir "$GIT_REPO"
  $ cd "$GIT_REPO"
  $ git init -q
  $ echo "this is file1" > file1
  $ git add file1
  $ git commit -am "Add file1" --date="1000000000 -0800"
  [main (root-commit) 200c0e8] Add file1
   Date: Sat Sep 8 17:46:40 2001 -0800
   1 file changed, 1 insertion(+)
   create mode 100644 file1
  $ git log
  commit 200c0e8395a7222c38cf9c3efdf734d2507fda90
  Author: mononoke <mononoke@mononoke>
  Date:   Sat Sep 8 17:46:40 2001 -0800
  
      Add file1

# Import it into Mononoke
  $ cd "$TESTTMP"
  $ gitimport -R repo "$GIT_REPO" --derive-hg full-repo
  [INFO] using repo "repo" repoid RepositoryId(1)
  [INFO] GitRepo:$TESTTMP/repo-git commit 1 of 1 - Oid:200c0e83 => Bid:d37ab145
  [INFO] Hg: Sha1(200c0e8395a7222c38cf9c3efdf734d2507fda90): HgManifestId(HgNodeHash(Sha1(009adbc8d457927d2e1883c08b0692bc45089839)))
  [INFO] Ref: "refs/heads/main": Some(ChangesetId(Blake2(d37ab14503b5323dd32b54f6b1da45c3e8add4dce31d6d28da89b9f3f27550b3)))

# gitimport does not create bookmarks without --generate-bookmarks
  $ admin bookmarks -R repo set main d37ab14503b5323dd32b54f6b1da45c3e8add4dce31d6d28da89b9f3f27550b3
  Creating publishing bookmark main at d37ab14503b5323dd32b54f6b1da45c3e8add4dce31d6d28da89b9f3f27550b3

  $ monolode start slapi
  slapi server is up at * (pid *) (glob)
  $ cd "$TESTTMP"
  $ sl clone -q mono:repo "$HG_REPO"
  $ cd "$HG_REPO"
  $ cat "file1"
  this is file1
  $ sl log -r main
  commit:      615f78daaab5
  bookmark:    remote/main
  hoistedname: main
  user:        mononoke <mononoke@mononoke>
  date:        Sat Sep 08 17:46:40 2001 -0800
  summary:     Add file1
  
# The committer date differs from the author date, so it is kept in the extras
  $ sl log -r main -T '{extras % "{extra}\n"}'
  branch=default
  committer=mononoke <mononoke@mononoke> 946684800 0
  convert_revision=200c0e8395a7222c38cf9c3efdf734d2507fda90
  hg-git-rename-source=git
