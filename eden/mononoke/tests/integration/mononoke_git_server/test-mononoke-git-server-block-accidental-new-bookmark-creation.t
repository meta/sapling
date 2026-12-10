# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#require jq
#debugruntest-compatible
#require git jq

#include "lib-git-tagged-repo-setup.t"

  $ cat > hook.json <<EOF
  > {
  >   "allow_creations_with_marker": {
  >     "marker": "@new-branch",
  >     "comparison_prefix": "heads/"
  >   },
  >   "bypass_for_bookmarks_matching_regex": "^heads/prefix.*"
  > }
  > EOF
  $ monolode config set -R repo \
  >   'repo_config.hook_definitions={"block_accidental_new_bookmark_creation": {"options_json": '"$(jq tojson hook.json)"'}}' \
  >   'repo_config.bookmark_rules={
  >     "all": {
  >       "includes": [{"regex": ".*"}],
  >       "hooks": {"block_accidental_new_bookmark_creation": true}
  >     }
  >   }'
  set repo_config.hook_definitions in the RepoSpec for repo
  set repo_config.bookmark_rules in the RepoSpec for repo
  $ monolode start git
  git server is up at * (pid *) (glob)
  $ monolode clone repo repo 2>/dev/null
  $ cd repo

# A new branch without the marker is rejected
  $ git checkout -b brand_new_branch
  Switched to a new branch 'brand_new_branch'
  $ echo new_file > new_file
  $ git add .
  $ git commit -qam "new commit"
  $ echo append >> new_file
  $ git add .
  $ git commit -qam "new commit"
  $ git push origin brand_new_branch
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   ! [remote rejected] brand_new_branch -> brand_new_branch (hooks failed:
    block_accidental_new_bookmark_creation for 2307d182492a0467ac583fa1135517ebd45a2615: Add "@new-branch: brand_new_branch" to the commit message to be able to create this branch.
  
  For more information about hooks and bypassing, refer https://fburl.com/wiki/mb4wtk1j)
  error: failed to push some refs to 'https://localhost:$LOCAL_PORT/repos/git/ro/repo.git'
  [1]

# With the marker in the commit message the push succeeds
  $ git commit --amend -m "@new-branch: brand_new_branch and rest of the message here"
  [brand_new_branch 691e02c] @new-branch: brand_new_branch and rest of the message here
   Date: Sat Jan 1 00:00:00 2000 +0000
   1 file changed, 1 insertion(+)
  $ git push origin brand_new_branch
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   * [new branch]      brand_new_branch -> brand_new_branch

# The marker can be in the middle of the message
  $ git checkout -b brand_new_branch2
  Switched to a new branch 'brand_new_branch2'
  $ echo append >> new_file
  $ git commit -a --amend -m "better change" -m "Summary:
  > @new-branch: brand_new_branch2
  > and rest of the message here"
  [brand_new_branch2 8c3df9f] better change
   Date: Sat Jan 1 00:00:00 2000 +0000
   1 file changed, 2 insertions(+)
  $ git show -s --format=%B HEAD
  better change
  
  Summary:
  @new-branch: brand_new_branch2
  and rest of the message here
  $ git push origin brand_new_branch2
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   * [new branch]      brand_new_branch2 -> brand_new_branch2
  $ git checkout -q HEAD^

# Branches matching the bypass regex need no marker
  $ git checkout -b prefix_should_land_as_is
  Switched to a new branch 'prefix_should_land_as_is'
  $ echo a_file > a_file
  $ git add .
  $ git commit -qam "new commit"
  $ git push origin prefix_should_land_as_is
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   * [new branch]      prefix_should_land_as_is -> prefix_should_land_as_is

# Other new branches still need it
  $ git switch -c different_new_branch
  Switched to a new branch 'different_new_branch'
  $ echo a_file >> a_file
  $ git add .
  $ git commit -qam "new commit"
  $ git push origin different_new_branch
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   ! [remote rejected] different_new_branch -> different_new_branch (hooks failed:
    block_accidental_new_bookmark_creation for 0c4bc7c3ca9c49c81125af10c4ea876929b40e1a: Add "@new-branch: different_new_branch" to the commit message to be able to create this branch.
  
  For more information about hooks and bypassing, refer https://fburl.com/wiki/mb4wtk1j)
  error: failed to push some refs to 'https://localhost:$LOCAL_PORT/repos/git/ro/repo.git'
  [1]
