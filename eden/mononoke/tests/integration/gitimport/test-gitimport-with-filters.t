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
  $ GIT_REPO_ORIGIN="${TESTTMP}/origin/repo-git"
  $ GIT_REPO="${TESTTMP}/repo-git"

# Setup git repository
  $ mkdir -p "$GIT_REPO_ORIGIN"
  $ cd "$GIT_REPO_ORIGIN"
  $ git init -q
  $ echo "this is file1" > file1
  $ git add file1
  $ git commit -qam "Add file1"
  $ git tag -a -m"new tag" first_tag
  $ git tag -a -m "changing tag" changing_tag
  $ tagged_commit=$(git rev-parse HEAD)
# Create a recursive tag to check if it gets imported
  $ git config advice.nestedTag false
  $ git tag -a recursive_tag -m "this recursive tag points to first_tag" $(git rev-parse first_tag)
  $ cd "$TESTTMP"
  $ git clone "$GIT_REPO_ORIGIN"
  Cloning into 'repo-git'...
  done.
  $ cd repo-git
  $ git fetch "$GIT_REPO_ORIGIN" +refs/*:refs/* --prune -u
  From $TESTTMP/origin/repo-git
   - [deleted]         (none)     -> origin/main
  *refs/remotes/origin/HEAD has become dangling* (glob)
  $ cd ..


# Import it into Mononoke with filtered refs. Only the filtered refs should appear as bookmarks
  $ cd "$TESTTMP"
  $ gitimport -R repo "$GIT_REPO" --concurrency 100 --include-refs refs/heads/main,refs/tags/first_tag --generate-bookmarks full-repo
  [INFO] using repo "repo" repoid RepositoryId(1)
  [INFO] GitRepo:$TESTTMP/repo-git commit 1 of 1 - Oid:8ce3eae4 => Bid:032cd4dc
  [INFO] Ref: "refs/heads/main": Some(ChangesetId(Blake2(032cd4dce0406f1c1dd1362b6c3c9f9bdfa82f2fc5615e237a890be4fe08b044)))
  [INFO] Ref: "refs/tags/changing_tag": Some(ChangesetId(Blake2(032cd4dce0406f1c1dd1362b6c3c9f9bdfa82f2fc5615e237a890be4fe08b044)))
  [INFO] Ref: "refs/tags/first_tag": Some(ChangesetId(Blake2(032cd4dce0406f1c1dd1362b6c3c9f9bdfa82f2fc5615e237a890be4fe08b044)))
  [INFO] Ref: "refs/tags/recursive_tag": Some(ChangesetId(Blake2(032cd4dce0406f1c1dd1362b6c3c9f9bdfa82f2fc5615e237a890be4fe08b044)))
  [INFO] Initializing repo: repo
  [INFO] Initialized repo: repo (1/1)
  [INFO] All repos initialized. It took: * seconds (glob)
  [INFO] Bookmark: "heads/main": ChangesetId(Blake2(032cd4dce0406f1c1dd1362b6c3c9f9bdfa82f2fc5615e237a890be4fe08b044)) (created)
  [INFO] Bookmark: "tags/first_tag": ChangesetId(Blake2(032cd4dce0406f1c1dd1362b6c3c9f9bdfa82f2fc5615e237a890be4fe08b044)) (created)

# Import the remaining refs in Mononoke excluding a single tag. That tag should not show up as a bookmark
  $ gitimport -R repo "$GIT_REPO" --concurrency 100 --exclude-refs refs/tags/recursive_tag --generate-bookmarks full-repo
  [INFO] using repo "repo" repoid RepositoryId(1)
  [INFO] GitRepo:$TESTTMP/repo-git 1 of 1 commit(s) already exist
  [INFO] Ref: "refs/heads/main": Some(ChangesetId(Blake2(032cd4dce0406f1c1dd1362b6c3c9f9bdfa82f2fc5615e237a890be4fe08b044)))
  [INFO] Ref: "refs/tags/changing_tag": Some(ChangesetId(Blake2(032cd4dce0406f1c1dd1362b6c3c9f9bdfa82f2fc5615e237a890be4fe08b044)))
  [INFO] Ref: "refs/tags/first_tag": Some(ChangesetId(Blake2(032cd4dce0406f1c1dd1362b6c3c9f9bdfa82f2fc5615e237a890be4fe08b044)))
  [INFO] Ref: "refs/tags/recursive_tag": Some(ChangesetId(Blake2(032cd4dce0406f1c1dd1362b6c3c9f9bdfa82f2fc5615e237a890be4fe08b044)))
  [INFO] Initializing repo: repo
  [INFO] Initialized repo: repo (1/1)
  [INFO] All repos initialized. It took: * seconds (glob)
  [INFO] Bookmark: "tags/changing_tag": ChangesetId(Blake2(032cd4dce0406f1c1dd1362b6c3c9f9bdfa82f2fc5615e237a890be4fe08b044)) (created)

# Cleanup must not delete a bookmark whose ref still exists in git but is excluded
# from this run. main is excluded here but still in git, so it survives.
  $ gitimport -R repo "$GIT_REPO" --concurrency 100 --exclude-refs refs/heads/main --generate-bookmarks --cleanup-mononoke-bookmarks full-repo
  [INFO] using repo "repo" repoid RepositoryId(1)
  [INFO] GitRepo:$TESTTMP/repo-git 1 of 1 commit(s) already exist
  [INFO] Ref: "refs/heads/main": Some(ChangesetId(Blake2(032cd4dce0406f1c1dd1362b6c3c9f9bdfa82f2fc5615e237a890be4fe08b044)))
  [INFO] Ref: "refs/tags/changing_tag": Some(ChangesetId(Blake2(032cd4dce0406f1c1dd1362b6c3c9f9bdfa82f2fc5615e237a890be4fe08b044)))
  [INFO] Ref: "refs/tags/first_tag": Some(ChangesetId(Blake2(032cd4dce0406f1c1dd1362b6c3c9f9bdfa82f2fc5615e237a890be4fe08b044)))
  [INFO] Ref: "refs/tags/recursive_tag": Some(ChangesetId(Blake2(032cd4dce0406f1c1dd1362b6c3c9f9bdfa82f2fc5615e237a890be4fe08b044)))
  [INFO] Initializing repo: repo
  [INFO] Initialized repo: repo (1/1)
  [INFO] All repos initialized. It took: * seconds (glob)
  [INFO] Bookmark: "tags/recursive_tag": ChangesetId(Blake2(032cd4dce0406f1c1dd1362b6c3c9f9bdfa82f2fc5615e237a890be4fe08b044)) (created)
  $ admin bookmarks -R repo get heads/main
  032cd4dce0406f1c1dd1362b6c3c9f9bdfa82f2fc5615e237a890be4fe08b044

# Same for --include-refs: refs present in git but omitted from the include list
# keep their bookmarks. Only main is generated; first_tag is omitted
# but still in git, so cleanup must not delete it.
  $ gitimport -R repo "$GIT_REPO" --concurrency 100 --include-refs refs/heads/main --generate-bookmarks --cleanup-mononoke-bookmarks full-repo
  [INFO] using repo "repo" repoid RepositoryId(1)
  [INFO] GitRepo:$TESTTMP/repo-git 1 of 1 commit(s) already exist
  [INFO] Ref: "refs/heads/main": Some(ChangesetId(Blake2(032cd4dce0406f1c1dd1362b6c3c9f9bdfa82f2fc5615e237a890be4fe08b044)))
  [INFO] Ref: "refs/tags/changing_tag": Some(ChangesetId(Blake2(032cd4dce0406f1c1dd1362b6c3c9f9bdfa82f2fc5615e237a890be4fe08b044)))
  [INFO] Ref: "refs/tags/first_tag": Some(ChangesetId(Blake2(032cd4dce0406f1c1dd1362b6c3c9f9bdfa82f2fc5615e237a890be4fe08b044)))
  [INFO] Ref: "refs/tags/recursive_tag": Some(ChangesetId(Blake2(032cd4dce0406f1c1dd1362b6c3c9f9bdfa82f2fc5615e237a890be4fe08b044)))
  [INFO] Initializing repo: repo
  [INFO] Initialized repo: repo (1/1)
  [INFO] All repos initialized. It took: * seconds (glob)
  $ admin bookmarks -R repo get tags/first_tag
  Metadata changeset for tag bookmark tags/first_tag: 
  5ca579c0e3ebea708371b65ce559e5a51b231ad1b6f3cdfd874ca27362a2a6a8
  Changeset pointed to by the tag bookmark tags/first_tag
  032cd4dce0406f1c1dd1362b6c3c9f9bdfa82f2fc5615e237a890be4fe08b044
