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
  $ GIT_REPO="${TESTTMP}/repo-git"

# Setup git repository
  $ mkdir -p "$GIT_REPO"
  $ cd "$GIT_REPO"
  $ git init -q
  $ echo "this is file1" > file1
  $ git add file1
# Create a commit that has a timezone offset
  $ git commit -qa -m "Commit with offset date time"
  $ git commit --amend --no-edit --date="12/12/12 4:40p +0800"
  [main 9695b5c] Commit with offset date time
   Date: Wed Dec 12 04:40:00 2012 +0800
   1 file changed, 1 insertion(+)
   create mode 100644 file1
  $ git show
  commit 9695b5ce077c0fba96f8e75694a4c02e4813bb87
  Author: mononoke <mononoke@mononoke>
  Date:   Wed Dec 12 04:40:00 2012 +0800
  
      Commit with offset date time
  
  diff --git a/file1 b/file1
  new file mode 100644
  index 0000000..433eb17
  --- /dev/null
  +++ b/file1
  @@ -0,0 +1 @@
  +this is file1

# Import it into Mononoke
  $ gitimport -R repo "$GIT_REPO" --concurrency 1 full-repo
  [INFO] using repo "repo" repoid RepositoryId(1)
  [INFO] GitRepo:$TESTTMP/repo-git commit 1 of 1 - Oid:9695b5ce => Bid:53be2f28
  [INFO] Ref: "refs/heads/main": Some(ChangesetId(Blake2(53be2f28390c43721be5fc1cdd54f24e1bc7875e0774b2e1bf9b4da150b21fa8)))


# Derive the git commit for this commit
  $ admin derived-data -R repo derive --rederive -T git_commits -i 53be2f28390c43721be5fc1cdd54f24e1bc7875e0774b2e1bf9b4da150b21fa8
  $ admin git-objects -R repo fetch --id 9695b5ce077c0fba96f8e75694a4c02e4813bb87
  The object is a Git Commit
  
  CommitRef {
      tree: "cb2ef838eb24e4667fee3a8b89c930234ae6e4bb",
      parents: [],
      author: "mononoke <mononoke@mononoke> 1355258400 +0800",
      committer: "mononoke <mononoke@mononoke> 946684800 +0000",
      encoding: None,
      message: "Commit with offset date time\n",
      extra_headers: [],
  }
  $ admin fetch -R repo -i 53be2f28390c43721be5fc1cdd54f24e1bc7875e0774b2e1bf9b4da150b21fa8
  BonsaiChangesetId: 53be2f28390c43721be5fc1cdd54f24e1bc7875e0774b2e1bf9b4da150b21fa8
  Author: mononoke <mononoke@mononoke>
  Message: Commit with offset date time
  
  FileChanges:
  	 ADDED/MODIFIED: file1 179d6c1fa76e759e00f5999c49430d9696671d1ebdc915314a600c46a18db653
  
