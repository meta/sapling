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
  $ mkdir dir
  $ echo "dir/file2" > dir/file2
  $ echo "file3" > file3
  $ echo "filetoremove" > filetoremove
  $ git add dir/file2 file3 filetoremove
  $ git commit -aqm "Add 3 more files"
  $ git rm filetoremove
  rm 'filetoremove'
  $ git commit -aqm "Remove one file"
  $ git log HEAD -n 1 --pretty=oneline
  69d481cfc9a21ef59b516c3de04cd742d059d345 Remove one file

# Import it into Mononoke
  $ cd "$TESTTMP"
  $ gitimport -R repo "$GIT_REPO" import-tree-as-single-bonsai-changeset 69d481cfc9a21ef59b516c3de04cd742d059d345
  [INFO] using repo "repo" repoid RepositoryId(1)
  [INFO] imported as 996a9fdfbf6ef7fe0e61e6f5da99f2189896379558cc24e9501b06b45350d489

# Validate if creating the commit also uploaded the raw commit blob
# The id of the blob should be the same as the commit object id
  $ ls "$MONOLODE_DIR"/data/blobs/blobs | grep "git_object" | grep "69d481cfc9a21ef59b516c3de04cd742d059d345"
  blob-repo0001.git_object.69d481cfc9a21ef59b516c3de04cd742d059d345

# gitimport does not create bookmarks for this import
  $ admin bookmarks -R repo set main 996a9fdfbf6ef7fe0e61e6f5da99f2189896379558cc24e9501b06b45350d489
  Creating publishing bookmark main at 996a9fdfbf6ef7fe0e61e6f5da99f2189896379558cc24e9501b06b45350d489

  $ monolode start slapi
  slapi server is up at * (pid *) (glob)
  $ cd "$TESTTMP"
  $ sl clone -q mono:repo "$HG_REPO"
  $ cd "$HG_REPO"
  $ cat file1
  this is file1
  $ cat dir/file2
  dir/file2
  $ cat file3
  file3
  $ [[ -e filetoremove ]]
  [1]
