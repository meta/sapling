# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible
#require git

#include "lib-git-push-setup.t"

  $ GIT_REPO="${TESTTMP}/repo-git"
  $ GIT_REPO_ALT="${TESTTMP}/repo-git-alt"

# Setup git repository: a commit, then one with a large file of random data
  $ monolode clone repo "$GIT_REPO" 2>/dev/null
  $ cd "$GIT_REPO"
  $ echo "this is file1" > file1
  $ git add file1
  $ git commit -qam "Add file1"
  >>> import os, pathlib
  >>> pathlib.Path(getenv("GIT_REPO"), "440_KB_file").write_bytes(os.urandom(440 * 1024)) and None
  $ git add 440_KB_file
  $ git commit -qam "Commit with large file"

# Push Git repository to Mononoke
  $ git push origin --all
  To https://*/repos/git/ro/repo.git (glob)
   * [new branch]      main -> main

# Clone the repo in alternative location
  $ monolode clone repo "$GIT_REPO_ALT" 2>/dev/null

# Push another commit on main from the first cloned repo
  $ cd "$GIT_REPO"
  $ echo "this is file3" > file3
  $ git add file3
  $ git commit -qam "Add file3"
  $ git push -q origin main

# The alternative repo checkout will not have the latest commit. Create a git branch pointing
# to the latest commit known to the alternative repo
  $ cd "$GIT_REPO_ALT"
  $ git checkout -b new_branch HEAD
  Switched to a new branch 'new_branch'
# Push this branch to the server. The commit that the branch points to is already known to the server.
# So essentially this should be a no-op push. However, due to an implementation bug we still end up sending data
# to the server for that commit that the server already has.

# Git has a work around for this with the "push.negotiate" config option which when set to true
# makes git negotiate with the server to find the common base so it doesn't have to send the extra data. In the
# below case without the option, git would have sent 440 KB+ of data. With it, it just sends 183 bytes.
  $ git -c push.negotiate=true push origin new_branch --verbose
  Pushing to https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
  POST git-receive-pack (183 bytes)
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   * [new branch]      new_branch -> new_branch
  updating local tracking ref 'refs/remotes/origin/new_branch'
