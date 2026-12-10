# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible
#require git

  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo repo --hg
  created repo repo (id 1)
  $ GIT_REPO_ORIGIN="${TESTTMP}/origin/repo-git"
  $ GIT_REPO="${TESTTMP}/repo-git"
  $ BUNDLE_PATH="${TESTTMP}/repo_bundle.bundle"

# Setup git repository
  $ mkdir -p "$GIT_REPO_ORIGIN"
  $ cd "$GIT_REPO_ORIGIN"
  $ git init -q
  $ echo "this is file1" > file1
  $ git add file1
  $ git commit -q -am "Add file1"
  $ git tag -a -m"new tag" first_tag
  $ echo "this is file2" > file2
  $ git add file2
  $ git commit -q -am "Add file2"
  $ git tag -a empty_tag -m ""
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

# Import it into Mononoke
  $ cd "$TESTTMP"
  $ gitimport -R repo --log-level WARN "$GIT_REPO" --generate-bookmarks full-repo

# Regenerate the Git repo out of the Mononoke repo
  $ admin git-bundle create from-repo -R repo --output-location "$BUNDLE_PATH"

# Create a new empty folder for containing the repo
  $ mkdir $TESTTMP/git_client_repo
  $ cd "$TESTTMP"
  $ git clone "$BUNDLE_PATH" git_client_repo
  Cloning into 'git_client_repo'...
  $ cd git_client_repo
  $ git fetch "$BUNDLE_PATH" +refs/*:refs/* --prune -u
  From $TESTTMP/repo_bundle.bundle
   - [deleted]         (none)     -> origin/main
  *refs/remotes/origin/HEAD has become dangling* (glob)
  $ cd ..

# Clone the repository
  $ monolode start slapi
  slapi server is up at * (pid *) (glob)
  $ sl clone -q mono:repo sl_repo --config remotenames.selectivepulldefault=heads/main
  $ cd sl_repo

# Add more commits to the Sapling repo
  $ echo "this is file3" > file3
  $ sl add
  adding file3
  $ sl commit -q -m "Add file3"
  $ echo "this is file4" > file4
  $ sl add
  adding file4
  $ sl commit -q -m "Add file4"
  $ echo "this is file5" > file5
  $ sl add
  adding file5
  $ sl commit -q -m "Add file5"

# Backup the created commits to commit cloud
  $ sl cloud backup
  commitcloud: head 'c2e143a98b79' hasn't been uploaded yet
  edenapi: queue 3 commits for upload
  edenapi: queue 3 files for upload
  edenapi: uploaded 3 files
  edenapi: queue 3 trees for upload
  edenapi: uploaded 3 trees
  edenapi: uploaded 3 changesets

# Get the bonsai changeset ID for the latest commit in the stack
  $ admin convert -R repo -f hg -t bonsai $(sl whereami) --derive
  19881757b04cb22f8c86ac8b30d0e7f8eb26348ee271ff6c1f0f9b4fabb266ac

# Generate a git bundle for the changes made in the draft commit
  $ admin git-bundle create from-repo -R repo --output-location "$BUNDLE_PATH" --have-heads da93dc81badd8d407db0f3219ec0ec78f1ef750ebfa95735bb483310371af80c --included-refs-with-value heads/main=19881757b04cb22f8c86ac8b30d0e7f8eb26348ee271ff6c1f0f9b4fabb266ac,heads/non_existent_ref=19881757b04cb22f8c86ac8b30d0e7f8eb26348ee271ff6c1f0f9b4fabb266ac

# Ensure that Git considers this a valid bundle
  $ cd $GIT_REPO
  $ git bundle verify -q $BUNDLE_PATH
  $TESTTMP/repo_bundle.bundle is okay

# Apply the bundle on the existing Git repo
  $ cd $TESTTMP/git_client_repo
  $ git pull -q "$BUNDLE_PATH"

# Get the repository log and verify that it has all the changes and draft commits from Mononoke
# Note the local main points at the 5th commit while the remote main points at the 2nd commit
# This indicates that if the repo was pushed, it would push the three draft commits which is exactly
# what we expected
  $ git log --pretty=format:"%h %an %s %D" --stat
  e959bd2 test Add file5 HEAD -> main
   file5 | 1 +
   1 file changed, 1 insertion(+)
  
  48a5147 test Add file4 
   file4 | 1 +
   1 file changed, 1 insertion(+)
  
  9250ce8 test Add file3 
   file3 | 1 +
   1 file changed, 1 insertion(+)
  
  e8615d6 mononoke Add file2 tag: empty_tag
   file2 | 1 +
   1 file changed, 1 insertion(+)
  
  8ce3eae mononoke Add file1 tag: first_tag
   file1 | 1 +
   1 file changed, 1 insertion(+)
