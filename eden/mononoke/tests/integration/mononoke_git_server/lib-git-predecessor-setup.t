# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

Shared setup for the predecessor tracking tests: the Meta-built git client,
which records the predecessors of rewritten commits, a git repo, `repo`, served
by the git server and SCS, and a clone of it with a base commit on `main`.
`scs_mutation COMMIT` prints the commit's mutation history as SCS reports it.
Included by test-*.t files.

  >>> import os
  >>> exec_path = os.path.join(getenv("TESTTMP"), "meta-git")
  >>> os.makedirs(exec_path)
  >>> os.symlink(getenv("META_GIT_CLIENT"), os.path.join(exec_path, "git"))
  >>> for helper in ["git-remote-http", "git-remote-https"]:
  ...     os.symlink(getenv("META_GIT_REMOTE_HTTP"), os.path.join(exec_path, helper))
  $ export GIT_EXEC_PATH="$TESTTMP/meta-git"
  $ export PATH="$TESTTMP/meta-git:$PATH"

  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo repo --git
  created repo repo (id 1)
  $ monolode start git scs
  git server is up at * (pid *) (glob)
  scs server is up at * (pid *) (glob)

  $ scs_mutation() {
  >   scsc git-mutation-history -R repo -i "$1" --json | jq -r 'if (.mutations | length) == 0 then "no mutations" else .mutations[] | "op: \(.op)\npredecessors: \(.predecessors | join(" "))" end'
  > }

  $ GIT_REPO="${TESTTMP}/repo-git"
  $ monolode clone repo "$GIT_REPO" 2>/dev/null
  $ cd "$GIT_REPO"
  $ git config commit.recordPredecessor true
  $ echo "base" > file.txt
  $ git add file.txt
  $ git commit -qam "base commit"
  $ BASE=$(git rev-parse HEAD)
  $ git push origin main
  To https://*/repos/git/ro/repo.git (glob)
   * [new branch]      main -> main
