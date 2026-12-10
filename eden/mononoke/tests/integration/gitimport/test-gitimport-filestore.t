# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible
#require git

#include "lib-gitimport.t"
  $ monolode create-repo repo --git
  created repo repo (id 1)
  $ monolode config set -R repo 'repo_config.filestore={"chunk_size": 10, "concurrency": 24}'
  set repo_config.filestore in the RepoSpec for repo
  $ GIT_REPO="${TESTTMP}/repo-git"

# Setup git repository
  $ mkdir "$GIT_REPO"
  $ cd "$GIT_REPO"
  $ git init -q
  $ echo "laaaaaaaaaarge file" > file1
  $ git add file1
  $ git commit -am "Add file1"
  [main (root-commit) 0ecc922] Add file1
   1 file changed, 1 insertion(+)
   create mode 100644 file1

# Import it into Mononoke
  $ cd "$TESTTMP"
  $ gitimport -R repo "$GIT_REPO" full-repo
  [INFO] using repo "repo" repoid RepositoryId(1)
  [INFO] GitRepo:$TESTTMP/repo-git commit 1 of 1 - Oid:0ecc922a => Bid:7f859bbf
  [INFO] Ref: "refs/heads/main": Some(ChangesetId(Blake2(7f859bbf14ca886913f4beb855cc0d01cfe7a5e65173bdb68333033cfbc629c5)))

  $ admin filestore -R repo is-chunked -i 48ef00ac63821b09154b55f1b380d253f936afb076a873e1bcc1d137c8b5bab2
  chunked
