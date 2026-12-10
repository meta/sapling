# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible
#require git jq

# Test: git rebase predecessor headers survive the full pipeline:
# Meta git client -> git push -> Mononoke git server -> SCS API (commit_git_mutation_history)

#include "lib-git-predecessor-setup.t"

Create a branch with a feature commit
  $ git checkout -qb feature_branch
  $ echo "feature work" > feature.txt
  $ git add feature.txt
  $ git commit -qam "feature commit"
  $ FEATURE_ORIG=$(git rev-parse HEAD)

Add a commit on main to create divergence
  $ git checkout -q main
  $ echo "main update" > main.txt
  $ git add main.txt
  $ git commit -qam "main update"

Rebase feature onto main
  $ git checkout -q feature_branch
  $ git rebase main
  Rebasing (1/1)* (glob)
  Successfully rebased and updated refs/heads/feature_branch.
  $ FEATURE_REBASED=$(git rev-parse HEAD)

Verify predecessor headers locally
  $ git cat-file -p HEAD | grep "^predecessor " | grep -q "$FEATURE_ORIG" && echo "local predecessor matches original"
  local predecessor matches original
  $ git cat-file -p HEAD | grep "^predecessor-op"
  predecessor-op rebase

Push and verify via commit_git_mutation_history SCS endpoint
  $ git push -q origin main feature_branch --force
  $ scs_mutation "$FEATURE_REBASED" | grep "predecessors:" | grep -q "$FEATURE_ORIG" && echo "predecessor matches original feature commit"
  predecessor matches original feature commit
  $ scs_mutation "$FEATURE_REBASED" | grep "op:"
  op: rebase

-- Multi-commit stack rebase: each commit tracks its own predecessor --

  $ git checkout -q main
  $ git checkout -qb stack_branch
  $ echo "stack1" > stack1.txt
  $ git add stack1.txt
  $ git commit -qam "stack commit 1"
  $ STACK1_ORIG=$(git rev-parse HEAD)
  $ echo "stack2" > stack2.txt
  $ git add stack2.txt
  $ git commit -qam "stack commit 2"
  $ STACK2_ORIG=$(git rev-parse HEAD)

Create divergence on main
  $ git checkout -q main
  $ echo "more main" > main2.txt
  $ git add main2.txt
  $ git commit -qam "main divergence"

Rebase the 2-commit stack
  $ git checkout -q stack_branch
  $ git rebase main
  Rebasing (1/2)* (glob)
  Rebasing (2/2)* (glob)
  Successfully rebased and updated refs/heads/stack_branch.
  $ STACK2_REBASED=$(git rev-parse HEAD)
  $ STACK1_REBASED=$(git rev-parse HEAD^)

Verify each commit in the stack has its own predecessor
  $ git cat-file -p HEAD | grep "^predecessor " | grep -q "$STACK2_ORIG" && echo "top commit predecessor matches"
  top commit predecessor matches
  $ git cat-file -p HEAD^ | grep "^predecessor " | grep -q "$STACK1_ORIG" && echo "bottom commit predecessor matches"
  bottom commit predecessor matches

Push and verify both via SCS
  $ git push -q origin main stack_branch --force
  $ scs_mutation "$STACK2_REBASED" | grep "predecessors:" | grep -q "$STACK2_ORIG" && echo "SCS: top commit predecessor matches"
  SCS: top commit predecessor matches
  $ scs_mutation "$STACK2_REBASED" | grep "op:"
  op: rebase
  $ scs_mutation "$STACK1_REBASED" | grep "predecessors:" | grep -q "$STACK1_ORIG" && echo "SCS: bottom commit predecessor matches"
  SCS: bottom commit predecessor matches
  $ scs_mutation "$STACK1_REBASED" | grep "op:"
  op: rebase
