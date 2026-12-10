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
  $ monolode config set -R repo \
  >   'repo_config.hook_definitions={
  >     "block_unclean_merge_commits": {
  >       "options_json": "{\"only_check_branches_matching_regex\": \"main\"}",
  >       "bypasses": [{"pushvar": "x-git-allow-unclean-merges=1"}]
  >     }
  >   }' \
  >   'repo_config.bookmark_rules={"all": {"includes": [{"regex": ".*"}], "hooks": {"block_unclean_merge_commits": true}}}'
  set repo_config.hook_definitions in the RepoSpec for repo
  set repo_config.bookmark_rules in the RepoSpec for repo

# Setup git repository
  $ GIT_REPO_ORIGIN="$TESTTMP/origin/repo-git"
  $ git init -q "$GIT_REPO_ORIGIN"
  $ cd "$GIT_REPO_ORIGIN"
  $ echo "this is file1" > file1
  $ git add file1
  $ git commit -qam "Add file1"
  $ cd "$TESTTMP"
  $ gitimport -R repo --log-level WARN "$GIT_REPO_ORIGIN" --generate-bookmarks full-repo
  $ monolode start git
  git server is up at * (pid *) (glob)
  $ monolode clone repo repo 2>/dev/null

# `createdivergentgitbranches B1 B2 FILE [CONTENT]` commits a change to file1 on
# each of B1 and B2 (creating them), then returns to the current branch.
  $ createdivergentgitbranches() {
  >   current=$(git rev-parse --abbrev-ref HEAD)
  >   if [ -n "$4" ]; then c1="$4"; c2="$4"; else c1="This is $3 on $1"; c2="This is $3 on $2"; fi
  >   git branch "$1" 2>/dev/null
  >   git branch "$2" 2>/dev/null
  >   git checkout "$1" -q
  >   echo "$c1" > file1
  >   git add .
  >   git commit -qam "Changed $3 on $1"
  >   git checkout "$2" -q
  >   echo "$c2" > file1
  >   git add .
  >   git commit -qam "Changed $3 on $2"
  >   git checkout "$current" -q
  > }
  $ showgitrepo() {
  >   git log --all --oneline --graph --decorate
  > }

  $ cd repo

# Let us set up two divergent branches and push them
  $ createdivergentgitbranches branch1 main file1
  $ git push --all
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
     8ce3eae..069b85c  main -> main
   * [new branch]      branch1 -> branch1

# Let us merge branch1 into main and resolve merge conflicts
  $ git merge branch1
  Auto-merging file1
  CONFLICT (content): Merge conflict in file1
  Automatic merge failed; fix conflicts and then commit the result.
  [1]
  $ echo "This is file1 after merging branch1 into main with resolved conflicts" > file1
  $ git commit -qam "Merge branch1 into main"

# The merge was not "clean"
  $ git show --pretty='' . | wc -l
  8

# This is how the repo looks like
  $ showgitrepo
  *   5069b0d (HEAD -> main) Merge branch1 into main
  |\  
  | * 10b934f (origin/branch1, branch1) Changed file1 on branch1
  * | 069b85c (origin/main, origin/HEAD) Changed file1 on main
  |/  
  * 8ce3eae Add file1

# Push should fail
  $ git push origin main
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   ! [remote rejected] main -> main (hooks failed:
    block_unclean_merge_commits for 5069b0df20bb3c102defc2f8ec9f595c5c939a84: The bookmark matching regex main can't have merge commits with conflicts, even if they have been resolved
  
  For more information about hooks and bypassing, refer https://fburl.com/wiki/mb4wtk1j)
  error: failed to push some refs to 'https://localhost:$LOCAL_PORT/repos/git/ro/repo.git'
  [1]

# Let us test the bypass now
  $ git -c http.extraHeader="x-git-allow-unclean-merges: 1" push --all 
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
     069b85c..5069b0d  main -> main

# Let us point both branches at the same commit and push it to the server so client and the server have the same baseline again
  $ git checkout branch1
  Switched to branch 'branch1'
  $ git merge main
  Updating 10b934f..5069b0d
  Fast-forward
   file1 | 2 +-
   1 file changed, 1 insertion(+), 1 deletion(-)
  $ git push --all
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
     10b934f..5069b0d  branch1 -> branch1

# This is how the repo looks like
  $ showgitrepo
  *   5069b0d (HEAD -> branch1, origin/main, origin/branch1, origin/HEAD, main) Merge branch1 into main
  |\  
  | * 10b934f Changed file1 on branch1
  * | 069b85c Changed file1 on main
  |/  
  * 8ce3eae Add file1

# Let us set up two divergent branches and push them
  $ createdivergentgitbranches branch1 main file1
  $ git push --all
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
     5069b0d..72e5dad  branch1 -> branch1
     5069b0d..d4ce482  main -> main

# Let us merge main into the branch the hook does not trigger on.
  $ git checkout branch1 -q
  $ git merge main
  Auto-merging file1
  CONFLICT (content): Merge conflict in file1
  Automatic merge failed; fix conflicts and then commit the result.
  [1]
  $ echo "This is file1 after merging main into branch1 resolving conflicts" > file1
  $ git commit -qam "Merge main into branch1"

# This is how the repo looks like
  $ showgitrepo
  *   a4a941d (HEAD -> branch1) Merge main into branch1
  |\  
  | * d4ce482 (origin/main, origin/HEAD, main) Changed file1 on main
  * | 72e5dad (origin/branch1) Changed file1 on branch1
  |/  
  *   5069b0d Merge branch1 into main
  |\  
  | * 10b934f Changed file1 on branch1
  * | 069b85c Changed file1 on main
  |/  
  * 8ce3eae Add file1

# The merge is unclean
  $ git show --pretty='' . | wc -l
  8

# Let us push everything up to this point.
# We are also pushing the commit that has an unclean merge but it is on a bookmark
# the hook does not run on because of the regex in the config so the push works.
  $ git push --all
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
     72e5dad..a4a941d  branch1 -> branch1

# Let us create one new commit on main
  $ git checkout main
  Switched to branch 'main'
  Your branch is up to date with 'origin/main'.
  $ echo "This is file2 on main" > file2
  $ git add .
  $ git commit -qam "Changed file2 on main"


# Let us create the clean merge commit on main by merging branch1 into it
  $ git merge branch1
  Merge made by the 'ort' strategy.
   file1 | 2 +-
   1 file changed, 1 insertion(+), 1 deletion(-)

# This is how the repo looks like
  $ showgitrepo
  *   4f9c19f (HEAD -> main) Merge branch 'branch1'
  |\  
  | *   a4a941d (origin/branch1, branch1) Merge main into branch1
  | |\  
  | * | 72e5dad Changed file1 on branch1
  * | | 236c765 Changed file2 on main
  | |/  
  |/|   
  * | d4ce482 (origin/main, origin/HEAD) Changed file1 on main
  |/  
  *   5069b0d Merge branch1 into main
  |\  
  | * 10b934f Changed file1 on branch1
  * | 069b85c Changed file1 on main
  |/  
  * 8ce3eae Add file1

# The merge is clean
  $ git show --pretty='' . | wc -l
  0

# Push should succeed as the merge is clean
  $ git push origin main
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
     d4ce482..4f9c19f  main -> main

# Set up new case with unclean merge and conflict resolved via deletion. The push
# should fail
  $ git -c http.extraHeader="x-git-allow-unclean-merges: 1" push --all
  Everything up-to-date
  $ git checkout branch1
  Switched to branch 'branch1'
  $ git merge main
  Updating a4a941d..4f9c19f
  Fast-forward
   file2 | 1 +
   1 file changed, 1 insertion(+)
   create mode 100644 file2
  $ git push --all
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
     a4a941d..4f9c19f  branch1 -> branch1

  $ createdivergentgitbranches branch1 main file1
  $ git checkout main -q
  $ git merge branch1
  Auto-merging file1
  CONFLICT (content): Merge conflict in file1
  Automatic merge failed; fix conflicts and then commit the result.
  [1]
  $ rm -rf file1
  $ git add .
  $ git commit -qam "Resolve merge by deleting file1"
  $ git show --pretty='' . | wc -l
  8
  $ git push origin main
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   ! [remote rejected] main -> main (hooks failed:
    block_unclean_merge_commits for d4b8f047ed8c7a09dfe4421a0e39333fcde37344: The bookmark matching regex main can't have merge commits with conflicts, even if they have been resolved
  
  For more information about hooks and bypassing, refer https://fburl.com/wiki/mb4wtk1j)
  error: failed to push some refs to 'https://localhost:$LOCAL_PORT/repos/git/ro/repo.git'
  [1]

# Set up new case when both parents introduced the same content, merge is clean and push succeeds
  $ git -c http.extraHeader="x-git-allow-unclean-merges: 1" push --all
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
     4f9c19f..0b8ac39  branch1 -> branch1
     4f9c19f..d4b8f04  main -> main
  $ git checkout branch1
  Switched to branch 'branch1'
  $ git merge main
  Updating 0b8ac39..d4b8f04
  Fast-forward
   file1 | 1 -
   1 file changed, 1 deletion(-)
   delete mode 100644 file1
  $ git push --all
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
     0b8ac39..d4b8f04  branch1 -> branch1
  $ createdivergentgitbranches branch1 main file1 file1content
  $ git checkout main -q
  $ git merge branch1
  Merge made by the 'ort' strategy.
  $ git show --pretty='' . | wc -l
  0
  $ git push origin main
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
     d4b8f04..9ef806d  main -> main

# Set up new case with conflicted parents but conflict resolving data to the same parent. This should succeed.
  $ git -c http.extraHeader="x-git-allow-unclean-merges: 1" push --all
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
     d4b8f04..ad6b4de  branch1 -> branch1
  $ git checkout branch1
  Switched to branch 'branch1'
  $ git merge main
  Updating ad6b4de..9ef806d
  Fast-forward
  $ git push --all
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
     ad6b4de..9ef806d  branch1 -> branch1
  $ createdivergentgitbranches branch1 main file1
  $ git checkout main -q
  $ cp file1 "${TESTTMP}/.file1"
  $ git merge branch1
  Auto-merging file1
  CONFLICT (content): Merge conflict in file1
  Automatic merge failed; fix conflicts and then commit the result.
  [1]
  $ mv "${TESTTMP}/.file1" file1
  $ git add .
  $ git commit -qam "Resolve merge conflict by taking changes from one of the parents as they are"
  $ git show --pretty='' . | wc -l
  0
  $ git push origin main
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
     9ef806d..4d53656  main -> main

# Set up new case with clean merge but changes in non-overlapping hunks
  $ git -c http.extraHeader="x-git-allow-unclean-merges: 1" push --all
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
     9ef806d..200fafb  branch1 -> branch1
  $ git checkout branch1
  Switched to branch 'branch1'
  $ git merge main
  Updating 200fafb..4d53656
  Fast-forward
   file1 | 2 +-
   1 file changed, 1 insertion(+), 1 deletion(-)
  $ cat >file1 <<EOF
  > a
  > a
  > a
  > a
  > a
  > a
  > a
  > a
  > a
  > a
  > a
  > a
  > a
  > a
  > a
  > a
  > a
  > a
  > a
  > a
  > a
  > a
  > a
  > a
  > a
  > a
  > a
  > a
  > a
  > a
  > a
  > a
  > a
  > a
  > a
  > a
  > a
  > a
  > a
  > a
  > a
  > a
  > EOF
  $ git commit -qam "base commit"
  $ git checkout main -q
  $ git merge branch1
  Updating 4d53656..54ce215
  Fast-forward
   file1 | 43 ++++++++++++++++++++++++++++++++++++++++++-
   1 file changed, 42 insertions(+), 1 deletion(-)
  $ cp file1 "${TESTTMP}/.file1"
  $ git push --all
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
     200fafb..54ce215  branch1 -> branch1
     4d53656..54ce215  main -> main
  $ showgitrepo
  * 54ce215 (HEAD -> main, origin/main, origin/branch1, origin/HEAD, branch1) base commit
  *   4d53656 Resolve merge conflict by taking changes from one of the parents as they are
  |\  
  | * 200fafb Changed file1 on branch1
  * | 405fe8b Changed file1 on main
  |/  
  *   9ef806d Merge branch 'branch1'
  |\  
  | * ad6b4de Changed file1 on branch1
  * | bef0be8 Changed file1 on main
  |/  
  *   d4b8f04 Resolve merge by deleting file1
  |\  
  | * 0b8ac39 Changed file1 on branch1
  * | 0a1b3ba Changed file1 on main
  |/  
  *   4f9c19f Merge branch 'branch1'
  |\  
  | *   a4a941d Merge main into branch1
  | |\  
  | * | 72e5dad Changed file1 on branch1
  * | | 236c765 Changed file2 on main
  | |/  
  |/|   
  * | d4ce482 Changed file1 on main
  |/  
  *   5069b0d Merge branch1 into main
  |\  
  | * 10b934f Changed file1 on branch1
  * | 069b85c Changed file1 on main
  |/  
  * 8ce3eae Add file1
  $ createdivergentgitbranches branch1 main file1 file1content
  $ git checkout main
  Already on 'main'
  Your branch is ahead of 'origin/main' by 1 commit.
    (use "git push" to publish your local commits)
  $ (cat "${TESTTMP}/.file1"; echo "last line") > file1
  $ git add .
  $ git commit --amend -m "main commit"
  [main 6260139] main commit
   Date: Sat Jan 1 00:00:00 2000 +0000
   1 file changed, 1 insertion(+)
  $ git checkout branch1
  Switched to branch 'branch1'
  $ (echo "first line"; cat "${TESTTMP}/.file1") > file1
  $ git add .
  $ git commit --amend -m "branch1 commit"
  [branch1 118fa43] branch1 commit
   Date: Sat Jan 1 00:00:00 2000 +0000
   1 file changed, 1 insertion(+)
  $ git checkout main -q
  $ git push --all
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
     54ce215..118fa43  branch1 -> branch1
     54ce215..6260139  main -> main
  $ git merge branch1
  Auto-merging file1
  Merge made by the 'ort' strategy.
   file1 | 1 +
   1 file changed, 1 insertion(+)
  $ git show --pretty='' . | wc -l
  0
  $ showgitrepo
  *   caa5d59 (HEAD -> main) Merge branch 'branch1'
  |\  
  | * 118fa43 (origin/branch1, branch1) branch1 commit
  * | 6260139 (origin/main, origin/HEAD) main commit
  |/  
  * 54ce215 base commit
  *   4d53656 Resolve merge conflict by taking changes from one of the parents as they are
  |\  
  | * 200fafb Changed file1 on branch1
  * | 405fe8b Changed file1 on main
  |/  
  *   9ef806d Merge branch 'branch1'
  |\  
  | * ad6b4de Changed file1 on branch1
  * | bef0be8 Changed file1 on main
  |/  
  *   d4b8f04 Resolve merge by deleting file1
  |\  
  | * 0b8ac39 Changed file1 on branch1
  * | 0a1b3ba Changed file1 on main
  |/  
  *   4f9c19f Merge branch 'branch1'
  |\  
  | *   a4a941d Merge main into branch1
  | |\  
  | * | 72e5dad Changed file1 on branch1
  * | | 236c765 Changed file2 on main
  | |/  
  |/|   
  * | d4ce482 Changed file1 on main
  |/  
  *   5069b0d Merge branch1 into main
  |\  
  | * 10b934f Changed file1 on branch1
  * | 069b85c Changed file1 on main
  |/  
  * 8ce3eae Add file1
# file1 is different in both parents but in non-overlapping hunks. Even thought git show is empty, we decided this should fail. 
  $ git push origin main
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   ! [remote rejected] main -> main (hooks failed:
    block_unclean_merge_commits for caa5d59f2ae9e65c1cd49d484f3e49dc85c2e553: The bookmark matching regex main can't have merge commits with conflicts, even if they have been resolved
  
  For more information about hooks and bypassing, refer https://fburl.com/wiki/mb4wtk1j)
  error: failed to push some refs to 'https://localhost:$LOCAL_PORT/repos/git/ro/repo.git'
  [1]


# Case with deletion where in one parent the file is deleted and in the other it has not been touched since the LCA
  $ git -c http.extraHeader="x-git-allow-unclean-merges: 1" push --all
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
     6260139..caa5d59  main -> main
  $ git checkout branch1
  Switched to branch 'branch1'
  $ git merge main
  Updating 118fa43..caa5d59
  Fast-forward
   file1 | 1 +
   1 file changed, 1 insertion(+)
  $ echo file1 > file1
  $ git commit -qam "base commit"
  $ git checkout main -q
  $ git merge branch1
  Updating caa5d59..3e945d8
  Fast-forward
   file1 | 45 +--------------------------------------------
   1 file changed, 1 insertion(+), 44 deletions(-)
  $ git push --all
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
     118fa43..3e945d8  branch1 -> branch1
     caa5d59..3e945d8  main -> main
  $ showgitrepo
  * 3e945d8 (HEAD -> main, origin/main, origin/branch1, origin/HEAD, branch1) base commit
  *   caa5d59 Merge branch 'branch1'
  |\  
  | * 118fa43 branch1 commit
  * | 6260139 main commit
  |/  
  * 54ce215 base commit
  *   4d53656 Resolve merge conflict by taking changes from one of the parents as they are
  |\  
  | * 200fafb Changed file1 on branch1
  * | 405fe8b Changed file1 on main
  |/  
  *   9ef806d Merge branch 'branch1'
  |\  
  | * ad6b4de Changed file1 on branch1
  * | bef0be8 Changed file1 on main
  |/  
  *   d4b8f04 Resolve merge by deleting file1
  |\  
  | * 0b8ac39 Changed file1 on branch1
  * | 0a1b3ba Changed file1 on main
  |/  
  *   4f9c19f Merge branch 'branch1'
  |\  
  | *   a4a941d Merge main into branch1
  | |\  
  | * | 72e5dad Changed file1 on branch1
  * | | 236c765 Changed file2 on main
  | |/  
  |/|   
  * | d4ce482 Changed file1 on main
  |/  
  *   5069b0d Merge branch1 into main
  |\  
  | * 10b934f Changed file1 on branch1
  * | 069b85c Changed file1 on main
  |/  
  * 8ce3eae Add file1
  $ createdivergentgitbranches branch1 main file1
  $ git checkout main -q
  $ git checkout HEAD~1 -- file1
  $ echo abcd > file3
  $ git add .
  $ git commit --amend -m "main commit"
  [main 27efcc6] main commit
   Date: Sat Jan 1 00:00:00 2000 +0000
   1 file changed, 1 insertion(+)
   create mode 100644 file3
  $ git checkout branch1
  Switched to branch 'branch1'
  $ rm file1
  $ git add .
  $ git commit --amend -m "branch1 commit"
  [branch1 38c0951] branch1 commit
   Date: Sat Jan 1 00:00:00 2000 +0000
   1 file changed, 1 deletion(-)
   delete mode 100644 file1
  $ git checkout main -q
  $ git push --all
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
     3e945d8..38c0951  branch1 -> branch1
     3e945d8..27efcc6  main -> main
  $ git merge branch1
  Merge made by the 'ort' strategy.
   file1 | 1 -
   1 file changed, 1 deletion(-)
   delete mode 100644 file1
  $ git show --pretty='' . | wc -l
  0
  $ showgitrepo
  *   d50313c (HEAD -> main) Merge branch 'branch1'
  |\  
  | * 38c0951 (origin/branch1, branch1) branch1 commit
  * | 27efcc6 (origin/main, origin/HEAD) main commit
  |/  
  * 3e945d8 base commit
  *   caa5d59 Merge branch 'branch1'
  |\  
  | * 118fa43 branch1 commit
  * | 6260139 main commit
  |/  
  * 54ce215 base commit
  *   4d53656 Resolve merge conflict by taking changes from one of the parents as they are
  |\  
  | * 200fafb Changed file1 on branch1
  * | 405fe8b Changed file1 on main
  |/  
  *   9ef806d Merge branch 'branch1'
  |\  
  | * ad6b4de Changed file1 on branch1
  * | bef0be8 Changed file1 on main
  |/  
  *   d4b8f04 Resolve merge by deleting file1
  |\  
  | * 0b8ac39 Changed file1 on branch1
  * | 0a1b3ba Changed file1 on main
  |/  
  *   4f9c19f Merge branch 'branch1'
  |\  
  | *   a4a941d Merge main into branch1
  | |\  
  | * | 72e5dad Changed file1 on branch1
  * | | 236c765 Changed file2 on main
  | |/  
  |/|   
  * | d4ce482 Changed file1 on main
  |/  
  *   5069b0d Merge branch1 into main
  |\  
  | * 10b934f Changed file1 on branch1
  * | 069b85c Changed file1 on main
  |/  
  * 8ce3eae Add file1
# This should succeed. file1 is different in both parents but one did not touch it since LCA
  $ git push origin main
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
     27efcc6..d50313c  main -> main

