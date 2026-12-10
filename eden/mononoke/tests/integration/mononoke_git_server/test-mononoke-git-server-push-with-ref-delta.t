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

# Setup git repository, with a file large enough for git to push a change to
# it as a delta against the version the server has
  $ mkdir -p "$GIT_REPO_ORIGIN"
  $ cd "$GIT_REPO_ORIGIN"
  $ git init -q
  $ echo "this is file1" > file1
  $ git add file1
  $ git commit -qam "Add file1"
  $ git tag -a -m "new tag" first_tag
  $ echo "this is file2" > file2
  >>> import pathlib
  >>> pathlib.Path(getenv("GIT_REPO_ORIGIN"), "large_file").write_bytes(bytes(500 * 1024)) and None
  $ git add .
  $ git commit -qam "Add file2 and large_file"
  $ git tag -a empty_tag -m ""
  $ cd "$TESTTMP"
  $ git clone "$GIT_REPO_ORIGIN"
  Cloning into 'repo-git'...
  done.

# Import it into Mononoke
  $ gitimport -R repo --log-level WARN "$GIT_REPO" --generate-bookmarks full-repo

# Start up the Mononoke Git Service
  $ monolode start git
  git server is up at * (pid *) (glob)
# Clone the Git repo from Mononoke
  $ monolode clone repo repo 2>/dev/null

# Drop the first 20 bytes of large_file and push the change
  $ cd repo
  >>> large_file = pathlib.Path(getenv("TESTTMP"), "repo", "large_file")
  >>> large_file.write_bytes(large_file.read_bytes()[20:]) and None
  $ git add .
  $ git commit -qam "Commit with modified large_file"
  $ git push origin --all --follow-tags
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
     611de34..3e30cbc  main -> main
