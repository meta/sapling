# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible
#require git jq

# Test: git commit --amend predecessor headers survive the full pipeline:
# Meta git client -> git push -> Mononoke git server -> SCS API (commit_git_mutation_history)

#include "lib-git-predecessor-setup.t"

Verify base commit has no mutation history
  $ scs_mutation "$BASE"
  no mutations

Amend the commit — this triggers predecessor injection
  $ echo "amended content" > file.txt
  $ git commit --amend -qam "amended commit"
  $ AMENDED=$(git rev-parse HEAD)

Verify predecessor headers locally
  $ git cat-file -p HEAD | grep "^predecessor " | grep -q "$BASE" && echo "local predecessor matches base"
  local predecessor matches base
  $ git cat-file -p HEAD | grep "^predecessor-op"
  predecessor-op amend

Push and verify via commit_git_mutation_history SCS endpoint
  $ git push -q origin main --force
  $ scs_mutation "$AMENDED" | grep "predecessors:" | grep -q "$BASE" && echo "predecessor matches base commit"
  predecessor matches base commit
  $ scs_mutation "$AMENDED" | grep "op:"
  op: amend

-- Successive amends: predecessor updates to latest, stale headers stripped --

  $ echo "v2 content" > file.txt
  $ git commit --amend -qam "second amend"
  $ AMENDED_V2=$(git rev-parse HEAD)

Verify locally that predecessor points to the first amend, not the base
  $ git cat-file -p HEAD | grep "^predecessor " | grep -q "$AMENDED" && echo "local predecessor matches first amend"
  local predecessor matches first amend

Verify stale predecessor (BASE) is NOT present
  $ git cat-file -p HEAD | grep "^predecessor " | grep -q "$BASE" && echo "FAIL: stale predecessor found" || echo "stale predecessor correctly stripped"
  stale predecessor correctly stripped

Push and verify via SCS
  $ git push -q origin main --force
  $ scs_mutation "$AMENDED_V2" | grep "predecessors:" | grep -q "$AMENDED" && echo "SCS predecessor matches first amend"
  SCS predecessor matches first amend

-- Amend chain pushed incrementally: A→B (push), B→C (push) --

Start fresh on a new branch to avoid confusion with prior amends
  $ git checkout -qb chain_test main
  $ echo "chain start" > chain.txt
  $ git add chain.txt
  $ git commit -qam "chain: version A"
  $ CHAIN_A=$(git rev-parse HEAD)

Push A
  $ git push -q origin chain_test --force

Verify A has no predecessor (it's a normal commit)
  $ scs_mutation "$CHAIN_A"
  no mutations

Amend A→B and push
  $ echo "chain v2" > chain.txt
  $ git commit --amend -qam "chain: version B"
  $ CHAIN_B=$(git rev-parse HEAD)
  $ git push -q origin chain_test --force

Verify B's immediate predecessor is A
  $ scs_mutation "$CHAIN_B" | grep "predecessors:" | grep -q "$CHAIN_A" && echo "B predecessor is A"
  B predecessor is A
  $ scs_mutation "$CHAIN_B" | grep "op:"
  op: amend

Amend B→C and push
  $ echo "chain v3" > chain.txt
  $ git commit --amend -qam "chain: version C"
  $ CHAIN_C=$(git rev-parse HEAD)
  $ git push -q origin chain_test --force

Querying C returns the full chain: C→B (amend) and B→A (amend)
  $ scs_mutation "$CHAIN_C" | grep "op:"
  op: amend
  op: amend
Chain includes both B and A as predecessors
  $ scs_mutation "$CHAIN_C" | grep "predecessors:" | grep -q "$CHAIN_B" && echo "chain includes B"
  chain includes B
  $ scs_mutation "$CHAIN_C" | grep "predecessors:" | grep -q "$CHAIN_A" && echo "chain includes A"
  chain includes A

Verify A is still queryable and has no predecessor
  $ scs_mutation "$CHAIN_A"
  no mutations

Verify B returns chain B→A (single hop)
  $ scs_mutation "$CHAIN_B" | grep "op:"
  op: amend
  $ scs_mutation "$CHAIN_B" | grep "predecessors:" | grep -q "$CHAIN_A" && echo "B chain: predecessor is A"
  B chain: predecessor is A
