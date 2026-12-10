# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible
#require git

# Test edge cases for shallow clone depth parameter:
# 1. Depth exceeding history length (should return all commits)
# 2. Very large depth values
# 3. Depth=1 on a single commit repository
# 4. Depth=1 on a repository with only root commit

  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo repo --git
  created repo repo (id 1)
  $ GIT_REPO_ORIGIN="${TESTTMP}/origin/repo-git"

# Setup git repository with 3 commits
  $ mkdir -p "$GIT_REPO_ORIGIN"
  $ cd "$GIT_REPO_ORIGIN"
  $ git init -q
  $ echo "content1" > file1
  $ git add .
  $ git commit -qam "C1: First commit"

  $ echo "content2" > file2
  $ git add .
  $ git commit -qam "C2: Second commit"

  $ echo "content3" > file3
  $ git add .
  $ git commit -qam "C3: Third commit"

# Import the repo into Mononoke
  $ cd "$TESTTMP"
  $ gitimport -R repo --log-level WARN "$GIT_REPO_ORIGIN" --generate-bookmarks full-repo

# Start up the Mononoke Git Service
  $ monolode start git
  git server is up at * (pid *) (glob)

# ============================================================
# TEST 1: Shallow clone with depth exceeding history length
# With only 3 commits, depth=10 should return all 3 commits
# ============================================================

  $ cd "$TESTTMP"
  $ monolode clone repo depth_exceeds_history -- --depth=10 2>/dev/null
  $ cd depth_exceeds_history

# Should have all 3 commits
  $ git rev-list --count HEAD
  3

# Verify we have all files
  $ ls file1 file2 file3
  file1
  file2
  file3

# The shallow file should NOT exist since we got the full history
  $ test -f .git/shallow && echo "shallow file exists" || echo "not shallow - full history"
  not shallow - full history

# ============================================================
# TEST 2: Shallow clone with very large depth value
# depth=999999 should effectively be a full clone
# ============================================================

  $ cd "$TESTTMP"
  $ monolode clone repo large_depth -- --depth=999999 2>/dev/null
  $ cd large_depth

# Should have all 3 commits
  $ git rev-list --count HEAD
  3

# The shallow file should NOT exist
  $ test -f .git/shallow && echo "shallow file exists" || echo "not shallow - full history"
  not shallow - full history

# ============================================================
# TEST 3: Shallow clone with depth=1 (normal case for reference)
# ============================================================

  $ cd "$TESTTMP"
  $ monolode clone repo depth_one -- --depth=1 2>/dev/null
  $ cd depth_one

# Should have exactly 1 commit
  $ git rev-list --count HEAD
  1

# Shallow file should exist
  $ test -f .git/shallow && echo "shallow clone confirmed"
  shallow clone confirmed

# But we should still have all the files from the tip
  $ ls file1 file2 file3
  file1
  file2
  file3

# ============================================================
# TEST 4: Compare Mononoke vs vanilla Git for depth exceeding history
# ============================================================

  $ cd "$TESTTMP"
  $ git clone -q --depth=10 file://"$GIT_REPO_ORIGIN" vanilla_depth_exceeds

  $ cd vanilla_depth_exceeds
  $ VANILLA_COUNT=$(git rev-list --count HEAD)

  $ cd "$TESTTMP/depth_exceeds_history"
  $ MONONOKE_COUNT=$(git rev-list --count HEAD)

  $ test "$VANILLA_COUNT" = "$MONONOKE_COUNT" && echo "commit counts match: $MONONOKE_COUNT"
  commit counts match: 3

# ============================================================
# TEST 5: Shallow clone with depth=2 (middle of history)
# ============================================================

  $ cd "$TESTTMP"
  $ monolode clone repo depth_two -- --depth=2 2>/dev/null
  $ cd depth_two

# Should have exactly 2 commits
  $ git rev-list --count HEAD
  2

# Shallow file should exist
  $ test -f .git/shallow && echo "shallow clone confirmed"
  shallow clone confirmed

# Should have all files (working copy is complete)
  $ ls file1 file2 file3
  file1
  file2
  file3
