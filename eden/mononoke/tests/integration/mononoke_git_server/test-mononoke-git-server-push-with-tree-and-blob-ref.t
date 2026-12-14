# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible
#require git jq

  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo repo --git
  created repo repo (id 1)
  $ monolode config set -R repo 'repo_config.update_logging_config.git_content_refs_logging_destination={"scribe": {"scribe_category": "mononoke_git_content_refs"}}'
  set repo_config.update_logging_config.git_content_refs_logging_destination in the RepoSpec for repo
  $ GIT_REPO_ORIGIN="${TESTTMP}/origin/repo-git"
  $ GIT_REPO="${TESTTMP}/repo-git"

# Setup git repository
  $ mkdir -p "$GIT_REPO_ORIGIN"
  $ cd "$GIT_REPO_ORIGIN"
  $ git init -q
  $ echo "this is file1" > file1
  $ git add file1
  $ git commit -qam "Add file1"
  $ git tag -a -m "new tag" first_tag
  $ echo "this is file2" > file2
  $ git add file2
  $ git commit -qam "Add file2"
  $ git tag -a empty_tag -m ""
  $ cd "$TESTTMP"
  $ git clone "$GIT_REPO_ORIGIN"
  Cloning into 'repo-git'...
  done.

# Import it into Mononoke
  $ cd "$TESTTMP"
  $ gitimport -R repo --log-level WARN "$GIT_REPO" --generate-bookmarks full-repo

# Start up the Mononoke Git Service
  $ monolode start git
  git server is up at * (pid *) (glob)
# Clone the Git repo from Mononoke
  $ monolode clone repo repo 2>/dev/null

# Add some new commits to the cloned repo and create a branch and tag
# pointing to non-commit/non-tag objects
  $ cd repo
  $ echo "newly added file" > new_file
  $ git add .
  $ git commit -qam "Commit with newly added file"
# Create a new branch that points to a tree instead of pointing to a commit
  $ echo $(git log --pretty=format:"%T" -1 HEAD) > .git/refs/heads/new_branch
# Create a new tag that points to a blob instead of pointing to a commit
  $ git tag -a push_tag $(git hash-object new_file) -m "Tag for push"

# Push the commit and the tag
  $ git push origin main push_tag
  To https://*/repos/git/ro/repo.git (glob)
     e8615d6..e8b927e  main -> main
   * [new tag]         push_tag -> push_tag

# Like Git, the server refuses to point a branch at anything but a commit, whether the branch is new
# or existing
  $ git push origin new_branch
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   ! [remote rejected] new_branch -> new_branch (trying to write non-commit object 215c6866a56fcc82c4b848cc199a4813e4a4c9bf to branch 'refs/heads/new_branch')
  error: failed to push some refs to 'https://localhost:$LOCAL_PORT/repos/git/ro/repo.git'
  [1]
  $ git push -f origin $(git log --pretty=format:"%T" -1 HEAD):refs/heads/main
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   ! [remote rejected] 215c6866a56fcc82c4b848cc199a4813e4a4c9bf -> main (trying to write non-commit object 215c6866a56fcc82c4b848cc199a4813e4a4c9bf to branch 'refs/heads/main')
  error: failed to push some refs to 'https://localhost:$LOCAL_PORT/repos/git/ro/repo.git'
  [1]
  $ git ls-remote origin refs/heads/main refs/heads/new_branch
  e8b927ed84aa5ab33aeada81770a2aaa94f111be	refs/heads/main

# Capture all the known Git objects from the repo, without the refused branch
  $ git update-ref -d refs/heads/new_branch
  $ git rev-list --objects --all | git cat-file --batch-check='%(objectname) %(objecttype) %(rest)' | sort > $TESTTMP/object_list

# Reclone the repo and validate that we get back all the expected objects
  $ cd $TESTTMP
  $ monolode clone repo new_repo -- --mirror 2>/dev/null
  $ cd new_repo
# Verify that we get the same Git repo back that we started with
  $ git rev-list --objects --all | git cat-file --batch-check='%(objectname) %(objecttype) %(rest)' | sort > $TESTTMP/new_object_list
  $ diff -u $TESTTMP/new_object_list $TESTTMP/object_list

# Attempt to delete the content refs. The server should error out with the message that the operation is not supported
  $ cd "$TESTTMP"/repo
  $ git push origin --delete push_tag
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   ! [remote rejected] push_tag (Deletion of refs pointing to trees or blobs (e.g. refs/tags/push_tag) is not permitted in Mononoke Git for repo repo)
  error: failed to push some refs to 'https://localhost:$LOCAL_PORT/repos/git/ro/repo.git'
  [1]

# Validate if the content refs moves got logged by Mononoke Git Content Refs logger
  $ sort "$MONOLODE_DIR/scribe/mononoke_git_content_refs" | jq '{repo_name,ref_name,git_hash,object_type}'
  {
    "repo_name": "repo",
    "ref_name": "tags/push_tag",
    "git_hash": "37741cfae6de6b691451fee448c5c3e160f454a5",
    "object_type": "blob"
  }
