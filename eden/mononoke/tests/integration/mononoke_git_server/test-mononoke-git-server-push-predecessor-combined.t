# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible
#require git jq

# Test: Combined operations — rebase then amend. The final predecessor should
# point to the rebased commit (from amend), not the original (from rebase).
# Also tests that a push with mixed predecessor/non-predecessor commits works.

#include "lib-git-predecessor-setup.t"

-- Rebase then amend: predecessor chain is rebase -> amend --

Create a feature branch
  $ git checkout -qb feature
  $ echo "feature" > feature.txt
  $ git add feature.txt
  $ git commit -qam "feature commit"
  $ FEATURE_ORIG=$(git rev-parse HEAD)

Create divergence
  $ git checkout -q main
  $ echo "main change" > main.txt
  $ git add main.txt
  $ git commit -qam "main change"

Rebase
  $ git checkout -q feature
  $ git rebase main
  Rebasing (1/1)* (glob)
  Successfully rebased and updated refs/heads/feature.
  $ FEATURE_REBASED=$(git rev-parse HEAD)

Verify rebase predecessor
  $ git cat-file -p HEAD | grep "^predecessor " | grep -q "$FEATURE_ORIG" && echo "after rebase: predecessor is original"
  after rebase: predecessor is original
  $ git cat-file -p HEAD | grep "^predecessor-op"
  predecessor-op rebase

Now amend the rebased commit
  $ echo "amended feature" > feature.txt
  $ git commit --amend -qam "amended rebased feature"
  $ FEATURE_AMENDED=$(git rev-parse HEAD)

After amend: predecessor should be the rebased commit, not the original
  $ git cat-file -p HEAD | grep "^predecessor " | grep -q "$FEATURE_REBASED" && echo "after amend: predecessor is rebased commit"
  after amend: predecessor is rebased commit
  $ git cat-file -p HEAD | grep "^predecessor " | grep -q "$FEATURE_ORIG" && echo "FAIL: predecessor is still original" || echo "original predecessor correctly replaced"
  original predecessor correctly replaced
  $ git cat-file -p HEAD | grep "^predecessor-op"
  predecessor-op amend

Push and verify via SCS
  $ git push -q origin main feature --force
  $ scs_mutation "$FEATURE_AMENDED" | grep "predecessors:" | grep -q "$FEATURE_REBASED" && echo "SCS: predecessor is rebased commit"
  SCS: predecessor is rebased commit
  $ scs_mutation "$FEATURE_AMENDED" | grep "op:"
  op: amend

-- Mixed push: predecessor and non-predecessor commits --

Create a normal commit (no predecessor) alongside the feature branch
  $ git checkout -q main
  $ echo "normal commit" > normal.txt
  $ git add normal.txt
  $ git commit -qam "normal commit with no predecessor"
  $ NORMAL=$(git rev-parse HEAD)

Push both branches
  $ git push -q origin main feature --force

Verify normal commit has no mutation history
  $ scs_mutation "$NORMAL"
  no mutations

Verify feature commit still has mutation history
  $ scs_mutation "$FEATURE_AMENDED" | grep "op:"
  op: amend

-- Message-only amend: no file changes, still tracks predecessor --

  $ git checkout -q main
  $ echo "msg test" > msgtest.txt
  $ git add msgtest.txt
  $ git commit -qam "original message"
  $ MSG_ORIG=$(git rev-parse HEAD)
  $ git commit --amend -qam "improved message"
  $ MSG_AMENDED=$(git rev-parse HEAD)

Verify predecessor even though only the message changed
  $ git cat-file -p HEAD | grep "^predecessor " | grep -q "$MSG_ORIG" && echo "message-only amend has predecessor"
  message-only amend has predecessor
  $ git cat-file -p HEAD | grep "^predecessor-op"
  predecessor-op amend

Push and verify
  $ git push -q origin main --force
  $ scs_mutation "$MSG_AMENDED" | grep "predecessors:" | grep -q "$MSG_ORIG" && echo "SCS: message-only amend predecessor matches"
  SCS: message-only amend predecessor matches

-- Cherry-pick to multiple branches: each target gets its own predecessor --

Create a source commit
  $ git checkout -q main
  $ echo "shared fix" > shared.txt
  $ git add shared.txt
  $ git commit -qam "shared fix commit"
  $ SHARED_SOURCE=$(git rev-parse HEAD)

Cherry-pick to branch_a (which has its own unique commit)
  $ git checkout -qb branch_a HEAD^
  $ echo "branch_a content" > branch_a.txt
  $ git add branch_a.txt
  $ git commit -qam "branch_a base"
  $ git cherry-pick "$SHARED_SOURCE" > /dev/null
  $ CP_BRANCH_A=$(git rev-parse HEAD)

Cherry-pick the same commit to branch_b (which also has its own unique commit)
  $ git checkout -qb branch_b main^
  $ echo "branch_b content" > branch_b.txt
  $ git add branch_b.txt
  $ git commit -qam "branch_b base"
  $ git cherry-pick "$SHARED_SOURCE" > /dev/null
  $ CP_BRANCH_B=$(git rev-parse HEAD)

Both cherry-picks should point to the same source but be different commits
(different parents means different hashes)
  $ test "$CP_BRANCH_A" != "$CP_BRANCH_B" && echo "cherry-picks are distinct commits"
  cherry-picks are distinct commits

Verify both locally
  $ git cat-file -p "$CP_BRANCH_A" | grep "^predecessor " | grep -q "$SHARED_SOURCE" && echo "branch_a predecessor matches source"
  branch_a predecessor matches source
  $ git cat-file -p "$CP_BRANCH_B" | grep "^predecessor " | grep -q "$SHARED_SOURCE" && echo "branch_b predecessor matches source"
  branch_b predecessor matches source

Push all branches and verify via SCS
  $ git push -q origin main branch_a branch_b --force
  $ scs_mutation "$CP_BRANCH_A" | grep "predecessors:" | grep -q "$SHARED_SOURCE" && echo "SCS: branch_a predecessor matches"
  SCS: branch_a predecessor matches
  $ scs_mutation "$CP_BRANCH_A" | grep "op:"
  op: cherry-pick
  $ scs_mutation "$CP_BRANCH_B" | grep "predecessors:" | grep -q "$SHARED_SOURCE" && echo "SCS: branch_b predecessor matches"
  SCS: branch_b predecessor matches
  $ scs_mutation "$CP_BRANCH_B" | grep "op:"
  op: cherry-pick

-- Rebase stack then amend top: complex multi-step mutation --

  $ git checkout -q main
  $ git checkout -qb complex_stack
  $ echo "commit 1" > c1.txt
  $ git add c1.txt
  $ git commit -qam "complex stack commit 1"
  $ C1_ORIG=$(git rev-parse HEAD)
  $ echo "commit 2" > c2.txt
  $ git add c2.txt
  $ git commit -qam "complex stack commit 2"
  $ C2_ORIG=$(git rev-parse HEAD)

Advance main
  $ git checkout -q main
  $ echo "advance" > advance.txt
  $ git add advance.txt
  $ git commit -qam "advance main"

Rebase the stack
  $ git checkout -q complex_stack
  $ git rebase main
  Rebasing (1/2)* (glob)
  Rebasing (2/2)* (glob)
  Successfully rebased and updated refs/heads/complex_stack.
  $ C2_REBASED=$(git rev-parse HEAD)
  $ C1_REBASED=$(git rev-parse HEAD^)

Now amend the top commit of the rebased stack
  $ echo "amended c2" > c2.txt
  $ git commit --amend -qam "complex stack commit 2 (amended after rebase)"
  $ C2_FINAL=$(git rev-parse HEAD)

The final commit's predecessor should be the rebased version (from amend),
not the original (from rebase) — amend replaces rebase's predecessor
  $ git cat-file -p HEAD | grep "^predecessor " | grep -q "$C2_REBASED" && echo "final predecessor is rebased commit"
  final predecessor is rebased commit
  $ git cat-file -p HEAD | grep "^predecessor-op"
  predecessor-op amend

The bottom commit should still have rebase predecessor
  $ git cat-file -p HEAD^ | grep "^predecessor " | grep -q "$C1_ORIG" && echo "bottom commit predecessor is original"
  bottom commit predecessor is original
  $ git cat-file -p HEAD^ | grep "^predecessor-op"
  predecessor-op rebase

Push and verify the full chain via SCS
  $ git push -q origin main complex_stack --force
  $ scs_mutation "$C2_FINAL" | grep "predecessors:" | grep -q "$C2_REBASED" && echo "SCS: top commit predecessor is rebased"
  SCS: top commit predecessor is rebased
  $ scs_mutation "$C2_FINAL" | grep "op:"
  op: amend
  $ scs_mutation "$C1_REBASED" | grep "predecessors:" | grep -q "$C1_ORIG" && echo "SCS: bottom commit predecessor is original"
  SCS: bottom commit predecessor is original
  $ scs_mutation "$C1_REBASED" | grep "op:"
  op: rebase
