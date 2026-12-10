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
  $ git commit -am "Add file1"
  [main (root-commit) 8ce3eae] Add file1
   1 file changed, 1 insertion(+)
   create mode 100644 file1
  $ git log
  commit 8ce3eae44760b500bf3f2c3922a95dcd3c908e9e
  Author: mononoke <mononoke@mononoke>
  Date:   Sat Jan 1 00:00:00 2000 +0000
  
      Add file1

  $ git checkout --orphan another_committer
  Switched to a new branch 'another_committer'
  $ echo "this is file1" > file1
  $ git add file1
  $ GIT_COMMITTER_NAME="second_committer" GIT_COMMITTER_EMAIL="second_committer@fb.com" GIT_COMMITTER_DATE="1000000000" git commit -am "Add file1"
  [another_committer (root-commit) 69a2653] Add file1
   Author: mononoke <mononoke@mononoke>
   1 file changed, 1 insertion(+)
   create mode 100644 file1
  $ git log --pretty=fuller
  commit 69a265312a2c29cdf5667ff401d895a66e6ac02a
  Author:     mononoke <mononoke@mononoke>
  AuthorDate: Sat Jan 1 00:00:00 2000 +0000
  Commit:     second_committer <second_committer@fb.com>
  CommitDate: Sun Sep 9 01:46:40 2001 +0000
  
      Add file1

# Import it into Mononoke
  $ cd "$TESTTMP"
  $ gitimport -R repo "$GIT_REPO" --derive-hg full-repo 2>&1 | grep -v '^\[WARN\]'
  [INFO] using repo "repo" repoid RepositoryId(1)
  [INFO] GitRepo:$TESTTMP/repo-git commit 2 of 2 - Oid:69a26531 => Bid:1213979c
  [INFO] Hg: Sha1(8ce3eae44760b500bf3f2c3922a95dcd3c908e9e): HgManifestId(HgNodeHash(Sha1(009adbc8d457927d2e1883c08b0692bc45089839)))
  [INFO] Hg: Sha1(69a265312a2c29cdf5667ff401d895a66e6ac02a): HgManifestId(HgNodeHash(Sha1(009adbc8d457927d2e1883c08b0692bc45089839)))
  [INFO] Ref: "refs/heads/another_committer": Some(ChangesetId(Blake2(1213979c6023f23e70dbe8845d773078ac1e0506bc2ab98382a329da0cb379a7)))
  [INFO] Ref: "refs/heads/main": Some(ChangesetId(Blake2(032cd4dce0406f1c1dd1362b6c3c9f9bdfa82f2fc5615e237a890be4fe08b044)))

# gitimport does not create bookmarks without --generate-bookmarks
  $ admin bookmarks -R repo set another_committer 1213979c6023f23e70dbe8845d773078ac1e0506bc2ab98382a329da0cb379a7
  Creating publishing bookmark another_committer at 1213979c6023f23e70dbe8845d773078ac1e0506bc2ab98382a329da0cb379a7
  $ admin bookmarks -R repo set main 032cd4dce0406f1c1dd1362b6c3c9f9bdfa82f2fc5615e237a890be4fe08b044
  Creating publishing bookmark main at 032cd4dce0406f1c1dd1362b6c3c9f9bdfa82f2fc5615e237a890be4fe08b044

  $ monolode start slapi
  slapi server is up at * (pid *) (glob)
  $ cd "$TESTTMP"
  $ sl clone -q mono:repo "$HG_REPO" --config remotenames.selectivepulldefault=main,another_committer
  $ cd "$HG_REPO"
  $ cat "file1"
  this is file1
  $ sl log -r main
  commit:      b48ed4600785
  bookmark:    remote/main
  hoistedname: main
  user:        mononoke <mononoke@mononoke>
  date:        Sat Jan 01 00:00:00 2000 +0000
  summary:     Add file1
  


# No committer extra here, because committer is the same as author
  $ sl log -r main -T '{extras}'
  branch=defaultconvert_revision=8ce3eae44760b500bf3f2c3922a95dcd3c908e9ehg-git-rename-source=git (no-eol)
  $ sl log -r another_committer -T '{extras}'
  branch=defaultcommitter=second_committer <second_committer@fb.com> 1000000000 0convert_revision=69a265312a2c29cdf5667ff401d895a66e6ac02ahg-git-rename-source=git (no-eol)
