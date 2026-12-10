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

# Setup git repository
  $ mkdir -p "$GIT_REPO_ORIGIN"
  $ cd "$GIT_REPO_ORIGIN"
  $ git init -q
  $ echo "this is fileA" > fileA
  $ git add fileA
  $ git commit -qam "Add fileA"
  $ git tag -a -m"new tag" first_tag
  $ echo "this is fileA.1" > fileA
  $ echo "this is fileB.this is fileB.this is fileB.this is fileB.this is fileB.this is fileB.this is fileB.this is fileB.this is fileBthis is fileB.this is fileB.this is fileB.this is fileBthis is fileBthis is fileBthis is fileB" > fileB
  $ git add .
  $ git commit -qam "Modified fileA -> fileA.1, Add fileB"
  $ echo "this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12" > fileA
  $ git add .
  $ git commit -qam "Modified fileA.1 -> fileA.12"
  $ echo "this is fileB.this is fileB.this is fileB.this is fileB.this is fileB.this is fileB.this is fileB.this is fileB.this is fileBthis is fileB.this is fileB.this is fileB.this is fileBthis is fileBthis is fileBthis is fileBthis is fileBthis is fileBthis is fileBthis is fileBthis is fileBthis is fileBthis is fileBthis is fileBthis is fileB" > fileB
  $ git add .
  $ git commit -qam "Modified fileB"
# Import the repo into Mononoke
  $ cd "$TESTTMP"
  $ gitimport -R repo --log-level WARN "$GIT_REPO_ORIGIN" --generate-bookmarks full-repo

# Start up the Mononoke Git Service
  $ monolode start git
  git server is up at * (pid *) (glob)

# Perform Mononoke clone with the depth of 1
  $ cd "$TESTTMP"
  $ monolode clone repo repo -- --depth=1 2>/dev/null
# Push to Mononoke from shallow cloned repo
  $ cd repo
  $ echo "this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12this is fileA.12" > fileA
  $ git add .
  $ git commit -qam "Modified fileA.12"
  $ git push origin --all
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
     5b3b465..f3b108f  main -> main
