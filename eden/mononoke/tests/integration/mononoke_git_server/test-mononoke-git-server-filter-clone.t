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

# Setup git repository
  $ mkdir -p "$GIT_REPO_ORIGIN"
  $ cd "$GIT_REPO_ORIGIN"
  $ git init -q
  $ echo "this is file1" > file1
  $ dd if=/dev/zero of=large_file bs=1048576 count=10
  $ git add .
  $ git commit -qam "Added file1 and large_file"
  $ git tag -a -m"new tag" first_tag
  $ echo "this is file2" > file2
  $ mkdir -p d1/d2/d3/d4/d5 && echo "this is file that is 5 levels deep" > d1/d2/d3/d4/d5/deep_file
  $ git add .
  $ git commit -qam "Add file2 and deep file"
  $ git tag -a empty_tag -m ""
  $ echo "this is modified large file" > large_file
  $ git add .
  $ git commit -qam "Modified large file"

# Import it into Mononoke
  $ cd "$TESTTMP"
  $ gitimport -R repo --log-level WARN "$GIT_REPO_ORIGIN" --generate-bookmarks full-repo

# Start up the Mononoke Git Service
  $ monolode start git
  git server is up at * (pid *) (glob)
# Partial clone the repo where the only allowed object type is tree (commits and tags are always included). Combine tree and blob filters
# on top where tree depth limit is 3 and blob size limit is 10MB. Since the only allowed type is trees, the blob filter should be ignored
  $ cd "$TESTTMP"
  $ git clone --filter=object:type=tree --filter=tree:3 --filter=blob:limit=10m --no-checkout file://"$GIT_REPO_ORIGIN"
  Cloning into 'repo-git'...

# Get the count of objects received as part of this clone. Use count-objects instead of rev-list to prevent Git from downloading missing objects
# from remote since this is a partial clone
  $ cd $GIT_REPO
  $ git count-objects -v | grep "in-pack"
  in-pack: 10

# Partial clone the repo from Mononoke and ensure we get the same number of objects
  $ monolode clone repo repo -- --filter=object:type=tree --filter=tree:3 --filter=blob:limit=10m --no-checkout 2>/dev/null

# Get the count of objects received as part of this clone. Use count-objects instead of rev-list to prevent Git from downloading missing objects
# from remote since this is a partial clone
  $ cd repo
  $ git count-objects -v | grep "in-pack"
  in-pack: 10

  $ cd "$TESTTMP"
  $ rm -rf $GIT_REPO

# Partial clone where we specify multiple allowed types but Git only picks the first one (blob in this case). Combine it with type specific filters.
# The tree filters should get ignored
  $ git clone --filter=object:type=blob --filter=object:type=tree --filter=tree:0 --filter=blob:limit=10m --no-checkout file://"$GIT_REPO_ORIGIN"
  Cloning into 'repo-git'...

# Get the count of objects received as part of this clone. Use count-objects instead of rev-list to prevent Git from downloading missing objects
# from remote since this is a partial clone
  $ cd $GIT_REPO
  $ git count-objects -v | grep "in-pack"
  in-pack: 5

# Partial clone the repo from Mononoke and ensure we get the same number of objects
  $ monolode clone repo repo -- --filter=object:type=blob --filter=object:type=tree --filter=tree:0 --filter=blob:limit=10m --no-checkout 2>/dev/null

# Get the count of objects received as part of this clone. Use count-objects instead of rev-list to prevent Git from downloading missing objects
# from remote since this is a partial clone
  $ cd repo
  $ git count-objects -v | grep "in-pack"
  in-pack: 5

  $ cd "$TESTTMP"
  $ rm -rf $GIT_REPO

# Perform partial clone by filtering everything except commits. However since commits and tags are explicitly part of client WANT requests those
# are ALWAYS sent by the server regardless of the filter
  $ git clone --filter=object:type=commit --no-checkout file://"$GIT_REPO_ORIGIN"
  Cloning into 'repo-git'...

# Get the count of objects received as part of this clone. Use count-objects instead of rev-list to prevent Git from downloading missing objects
# from remote since this is a partial clone
  $ cd $GIT_REPO
  $ git count-objects -v | grep "in-pack"
  in-pack: 5

# Partial clone the repo from Mononoke and ensure we get the same number of objects
  $ monolode clone repo repo -- --filter=object:type=commit --no-checkout 2>/dev/null

# Get the count of objects received as part of this clone. Use count-objects instead of rev-list to prevent Git from downloading missing objects
# from remote since this is a partial clone
  $ cd repo
  $ git count-objects -v | grep "in-pack"
  in-pack: 5

# Using rev-list we can validate the lazy on-demand download of objects by Git works for partial repos
  $ cd $GIT_REPO
  $ git rev-list --objects --all | git cat-file --batch-check='%(objectname) %(objecttype) %(rest)' | sort > $TESTTMP/object_list

# Do the same for the Mononoke Git repo
  $ cd repo
  $ git rev-list --objects --all 2>/dev/null | git cat-file --batch-check='%(objectname) %(objecttype) %(rest)' | sort > $TESTTMP/new_object_list

# Validate that after downloading all the required objects, we have the same state of repo in both cases
  $ diff -u $TESTTMP/new_object_list $TESTTMP/object_list
