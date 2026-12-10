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
  $ git checkout -b "another_branch"
  Switched to a new branch 'another_branch'
  $ git checkout main
  Switched to branch 'main'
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
   - [deleted]         (none)         -> origin/another_branch
   - [deleted]         (none)         -> origin/main
  *refs/remotes/origin/HEAD has become dangling* (glob)
   * [new branch]      another_branch -> another_branch
  $ git branch "a_ref_prefixed_by_remotes_origin"
  $ git update-ref refs/remotes/origin/a_ref_prefixed_by_remotes_origin a_ref_prefixed_by_remotes_origin
  $ git branch -d a_ref_prefixed_by_remotes_origin
  Deleted branch a_ref_prefixed_by_remotes_origin (was 8ce3eae).
  $ cd ..


# Import it into Mononoke. Note: cleanup-mononoke-bookmarks does nothing here, but we want to show that it doesn't.
  $ cd "$TESTTMP"
  $ gitimport -R repo "$GIT_REPO" --concurrency 100 --generate-bookmarks --cleanup-mononoke-bookmarks full-repo
  [INFO] using repo "repo" repoid RepositoryId(1)
  [INFO] GitRepo:$TESTTMP/repo-git commit 1 of 1 - Oid:8ce3eae4 => Bid:032cd4dc
  [INFO] Ref: "refs/heads/another_branch": Some(ChangesetId(Blake2(032cd4dce0406f1c1dd1362b6c3c9f9bdfa82f2fc5615e237a890be4fe08b044)))
  [INFO] Ref: "refs/heads/main": Some(ChangesetId(Blake2(032cd4dce0406f1c1dd1362b6c3c9f9bdfa82f2fc5615e237a890be4fe08b044)))
  [INFO] Ref: "refs/remotes/origin/a_ref_prefixed_by_remotes_origin": Some(ChangesetId(Blake2(032cd4dce0406f1c1dd1362b6c3c9f9bdfa82f2fc5615e237a890be4fe08b044)))
  [INFO] Ref: "refs/tags/changing_tag": Some(ChangesetId(Blake2(032cd4dce0406f1c1dd1362b6c3c9f9bdfa82f2fc5615e237a890be4fe08b044)))
  [INFO] Ref: "refs/tags/first_tag": Some(ChangesetId(Blake2(032cd4dce0406f1c1dd1362b6c3c9f9bdfa82f2fc5615e237a890be4fe08b044)))
  [INFO] Ref: "refs/tags/recursive_tag": Some(ChangesetId(Blake2(032cd4dce0406f1c1dd1362b6c3c9f9bdfa82f2fc5615e237a890be4fe08b044)))
  [INFO] Initializing repo: repo
  [INFO] Initialized repo: repo (1/1)
  [INFO] All repos initialized. It took: * seconds (glob)
  [INFO] Bookmark: "heads/another_branch": ChangesetId(Blake2(032cd4dce0406f1c1dd1362b6c3c9f9bdfa82f2fc5615e237a890be4fe08b044)) (created)
  [INFO] Bookmark: "heads/main": ChangesetId(Blake2(032cd4dce0406f1c1dd1362b6c3c9f9bdfa82f2fc5615e237a890be4fe08b044)) (created)
  [INFO] Bookmark: "remotes/origin/a_ref_prefixed_by_remotes_origin": ChangesetId(Blake2(032cd4dce0406f1c1dd1362b6c3c9f9bdfa82f2fc5615e237a890be4fe08b044)) (created)
  [INFO] Bookmark: "tags/changing_tag": ChangesetId(Blake2(032cd4dce0406f1c1dd1362b6c3c9f9bdfa82f2fc5615e237a890be4fe08b044)) (created)
  [INFO] Bookmark: "tags/first_tag": ChangesetId(Blake2(032cd4dce0406f1c1dd1362b6c3c9f9bdfa82f2fc5615e237a890be4fe08b044)) (created)
  [INFO] Bookmark: "tags/recursive_tag": ChangesetId(Blake2(032cd4dce0406f1c1dd1362b6c3c9f9bdfa82f2fc5615e237a890be4fe08b044)) (created)


# Delete some refs from the git repo
  $ cd "$GIT_REPO"
  $ git tag --delete first_tag
  Deleted tag 'first_tag' (was 8963e1f)
  $ git push --delete origin refs/tags/first_tag
  To $TESTTMP/origin/repo-git
   - [deleted]         first_tag
  $ git branch --delete another_branch
  Deleted branch another_branch (was 8ce3eae).
  $ git push --delete origin refs/heads/another_branch
  To $TESTTMP/origin/repo-git
   - [deleted]         another_branch

# For now, the tag and ref are still in Mononoke
  $ admin bookmarks -R repo get tags/first_tag
  Metadata changeset for tag bookmark tags/first_tag: 
  5ca579c0e3ebea708371b65ce559e5a51b231ad1b6f3cdfd874ca27362a2a6a8
  Changeset pointed to by the tag bookmark tags/first_tag
  032cd4dce0406f1c1dd1362b6c3c9f9bdfa82f2fc5615e237a890be4fe08b044
  $ admin bookmarks -R repo get heads/another_branch
  032cd4dce0406f1c1dd1362b6c3c9f9bdfa82f2fc5615e237a890be4fe08b044

# Re-import
  $ cd "$TESTTMP"
  $ gitimport -R repo "$GIT_REPO" --generate-bookmarks --cleanup-mononoke-bookmarks full-repo
  [INFO] using repo "repo" repoid RepositoryId(1)
  [INFO] GitRepo:$TESTTMP/repo-git 1 of 1 commit(s) already exist
  [INFO] Ref: "refs/heads/main": Some(ChangesetId(Blake2(032cd4dce0406f1c1dd1362b6c3c9f9bdfa82f2fc5615e237a890be4fe08b044)))
  [INFO] Ref: "refs/remotes/origin/a_ref_prefixed_by_remotes_origin": Some(ChangesetId(Blake2(032cd4dce0406f1c1dd1362b6c3c9f9bdfa82f2fc5615e237a890be4fe08b044)))
  [INFO] Ref: "refs/tags/changing_tag": Some(ChangesetId(Blake2(032cd4dce0406f1c1dd1362b6c3c9f9bdfa82f2fc5615e237a890be4fe08b044)))
  [INFO] Ref: "refs/tags/recursive_tag": Some(ChangesetId(Blake2(032cd4dce0406f1c1dd1362b6c3c9f9bdfa82f2fc5615e237a890be4fe08b044)))
  [INFO] Initializing repo: repo
  [INFO] Initialized repo: repo (1/1)
  [INFO] All repos initialized. It took: * seconds (glob)
  [INFO] Bookmark: "heads/another_branch": ChangesetId(Blake2(032cd4dce0406f1c1dd1362b6c3c9f9bdfa82f2fc5615e237a890be4fe08b044)) (deleted)
  [INFO] Bookmark: "tags/first_tag": ChangesetId(Blake2(032cd4dce0406f1c1dd1362b6c3c9f9bdfa82f2fc5615e237a890be4fe08b044)) (deleted)

# The tag and ref are no longer in Mononoke
  $ admin bookmarks -R repo get tags/first_tag
  (not set)
  $ admin bookmarks -R repo get heads/another_branch
  (not set)
