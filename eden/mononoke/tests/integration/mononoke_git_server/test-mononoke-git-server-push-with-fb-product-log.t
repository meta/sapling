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
  $ GIT_REPO_ORIGIN="${TESTTMP}/origin/repo-git"
  $ GIT_REPO="${TESTTMP}/repo-git"
  $ SCUBA="$MONOLODE_DIR/logs/git_scuba.json"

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

  $ cd "$TESTTMP"
  $ git clone --mirror "$GIT_REPO_ORIGIN" repo-git
  Cloning into bare repository 'repo-git'...
  done.

# Import it into Mononoke
  $ gitimport -R repo --log-level WARN "$GIT_REPO" --generate-bookmarks full-repo

# Start up the Mononoke Git Service
  $ monolode start git
  git server is up at * (pid *) (glob)
# Clone the Git repo from Mononoke
  $ monolode clone repo repo 2>/dev/null
  $ cd repo

# Add some new commits to the main branch
  $ echo "Just another file" > another_file
  $ git add .
  $ git commit -qam "Another commit on main"

# Push all the changes made so far
  $ git -c http.extraHeader="x-fb-product-log: git:123:pid1234_5678" push origin main
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
     e8615d6..eb1ada2  main -> main

# Verify the push's product log header got recorded in scuba
  $ jq -r 'select(.normal.log_tag == "MononokeGit Request Processed") | .normal.x_fb_product_log // empty' "$SCUBA" | sort -u
  git:123:pid1234_5678
