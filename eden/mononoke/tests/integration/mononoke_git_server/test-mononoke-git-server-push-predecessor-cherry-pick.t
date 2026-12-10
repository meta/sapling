# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible
#require git jq

# Test: git cherry-pick predecessor headers survive the full pipeline:
# Meta git client -> git push -> Mononoke git server -> SCS API (commit_git_mutation_history)

#include "lib-git-predecessor-setup.t"

Create a branch with a commit to cherry-pick
  $ git checkout -qb source_branch
  $ echo "cherry content" > cherry.txt
  $ git add cherry.txt
  $ git commit -qam "commit to cherry-pick"
  $ CHERRY_SOURCE=$(git rev-parse HEAD)

Cherry-pick onto main
  $ git checkout -q main
  $ git cherry-pick "$CHERRY_SOURCE" > /dev/null
  $ CHERRY_PICKED=$(git rev-parse HEAD)

Verify predecessor headers locally
  $ git cat-file -p HEAD | grep "^predecessor " | grep -q "$CHERRY_SOURCE" && echo "local predecessor matches source"
  local predecessor matches source
  $ git cat-file -p HEAD | grep "^predecessor-op"
  predecessor-op cherry-pick

Push and verify via commit_git_mutation_history SCS endpoint
  $ git push -q origin main --force
  $ scs_mutation "$CHERRY_PICKED" | grep "predecessors:" | grep -q "$CHERRY_SOURCE" && echo "predecessor matches cherry-pick source"
  predecessor matches cherry-pick source
  $ scs_mutation "$CHERRY_PICKED" | grep "op:"
  op: cherry-pick
