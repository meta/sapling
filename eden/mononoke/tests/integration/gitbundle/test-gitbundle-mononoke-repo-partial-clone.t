# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible
#require git

  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo repo --git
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


# Add more commits to the Git repo
  $ cd "$GIT_REPO_ORIGIN"
  $ echo "this is file3" > file3
  $ git add .
  $ git commit -q -am "Add file3"
  $ git tag -a file3_tag -m "Tag for file 3"
  $ echo "this is file4" > file4
  $ git add .
  $ git commit -q -am "Add file4"
  $ git tag -a file4_tag -m "Tag for file 4"
  $ cd $GIT_REPO
  $ git pull -q --tags
  $ git fetch "$GIT_REPO_ORIGIN" +refs/*:refs/* --prune -u
  From $TESTTMP/origin/repo-git
   - [deleted]         (none)     -> origin/main
  *refs/remotes/origin/HEAD has become dangling* (glob)

# Capture all the known Git objects from the repo
  $ git rev-list --objects --all | git cat-file --batch-check='%(objectname) %(objecttype) %(rest)' | sort > $TESTTMP/object_list

# Get the repository log
  $ git log --pretty=format:"%h %an %s %D"
  2fffba3 mononoke Add file4 HEAD -> main, tag: file4_tag
  bfc616e mononoke Add file3 tag: file3_tag
  e8615d6 mononoke Add file2 tag: empty_tag
  8ce3eae mononoke Add file1 tag: first_tag (no-eol)

# Import the new commits into Mononoke
  $ cd "$TESTTMP"
  $ gitimport -R repo --log-level WARN "$GIT_REPO" --generate-bookmarks full-repo

# We already have the repo generated uptill da93dc81badd8d407db0f3219ec0ec78f1ef750ebfa95735bb483310371af80c from the earlier clone from bundle
# Let's generate a bundle of the partial state of the repo after the known head
  $ admin git-bundle create from-repo -R repo --output-location "$BUNDLE_PATH" --have-heads da93dc81badd8d407db0f3219ec0ec78f1ef750ebfa95735bb483310371af80c
# Ensure that Git considers this a valid bundle
  $ cd $GIT_REPO
  $ git bundle verify -q $BUNDLE_PATH
  $TESTTMP/repo_bundle.bundle is okay

# Create a new empty folder for containing the repo
  $ cd $TESTTMP/git_client_repo
  $ git pull -q "$BUNDLE_PATH" --tags

# Get the repository log and verify if its the same as earlier. NOTE: The origin (remote) refs will not
# match because currently the bundle only updates local branches/tags. Future changes will (optionally) include remote
# branches as well
  $ git log --pretty=format:"%h %an %s %D"
  2fffba3 mononoke Add file4 HEAD -> main, tag: file4_tag
  bfc616e mononoke Add file3 tag: file3_tag
  e8615d6 mononoke Add file2 tag: empty_tag
  8ce3eae mononoke Add file1 tag: first_tag (no-eol)

# Dump all the known Git objects into a file
  $ git rev-list --objects --all | git cat-file --batch-check='%(objectname) %(objecttype) %(rest)' | sort > $TESTTMP/new_object_list

# Ensure that there are no differences between the set of objects by diffing both object list files
  $ diff -u $TESTTMP/new_object_list $TESTTMP/object_list
