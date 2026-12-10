# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible
#require git
#testcases with-markers-disallowed with-markers-allowed with-new-submodules-disallowed

#include "lib-git-tagged-repo-setup.t"

#if with-markers-allowed
  $ monolode config set -R repo \
  >   'repo_config.hook_definitions={
  >     "limit_submodule_edits": {
  >       "options_json": "{\"allow_edits_with_marker\": \"@update-submodule\", \"disallow_new_submodules\": false}"
  >     }
  >   }' \
  >   'repo_config.bookmark_rules={"main": {"includes": [{"name": "heads/main"}], "hooks": {"limit_submodule_edits": true}}}'
  set repo_config.hook_definitions in the RepoSpec for repo
  set repo_config.bookmark_rules in the RepoSpec for repo
#endif

#if with-new-submodules-disallowed
  $ monolode config set -R repo \
  >   'repo_config.hook_definitions={
  >     "limit_submodule_edits": {
  >       "options_json": "{\"allow_edits_with_marker\": \"@update-submodule\", \"disallow_new_submodules\": true}",
  >       "bypasses": [{"pushvar": "x-git-allow-new-submodules=1"}]
  >     }
  >   }' \
  >   'repo_config.bookmark_rules={"main": {"includes": [{"name": "heads/main"}], "hooks": {"limit_submodule_edits": true}}}'
  set repo_config.hook_definitions in the RepoSpec for repo
  set repo_config.bookmark_rules in the RepoSpec for repo
#endif

#if with-markers-disallowed
  $ monolode config set -R repo \
  >   'repo_config.hook_definitions={"limit_submodule_edits": {"options_json": "{}"}}' \
  >   'repo_config.bookmark_rules={"main": {"includes": [{"name": "heads/main"}], "hooks": {"limit_submodule_edits": true}}}'
  set repo_config.hook_definitions in the RepoSpec for repo
  set repo_config.bookmark_rules in the RepoSpec for repo
#endif

  $ monolode start git
  git server is up at * (pid *) (glob)
  $ monolode clone repo repo 2>/dev/null

# Create a repo that will be a submodule in the main one
  $ GIT_REPO_SUBMODULE="$TESTTMP/origin/repo-submodule-git"
  $ git init -q "$GIT_REPO_SUBMODULE"
  $ cd "$GIT_REPO_SUBMODULE"
  $ echo "this is file1" > file1
  $ git add file1
  $ git commit -qam "Add file1"
  $ cd "$TESTTMP/repo"

# Push a plain commit, then one adding a submodule
  $ touch file
  $ git add .
  $ git commit -qam "Commit with a simple file"
  $ git push origin --all
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
     *..*  main -> main (glob)

  $ git submodule add "$GIT_REPO_SUBMODULE" submodule_path
  Cloning into '$TESTTMP/repo/submodule_path'...
  done.
  $ git add .
  $ git commit -qam "Commit with submodule"

#if with-markers-allowed
  $ git push origin --all
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   ! [remote rejected] main -> main (hooks failed:
    limit_submodule_edits for *: Commit creates or edits submodules at the following paths: (glob)
      - submodule_path
    If you did mean to do this, add the following lines to your commit message:
    @update-submodule: submodule_path
  
  For more information about hooks and bypassing, refer https://fburl.com/wiki/mb4wtk1j)
  error: failed to push some refs to 'https://localhost:$LOCAL_PORT/repos/git/ro/repo.git'
  [1]
#endif

#if with-new-submodules-disallowed
  $ git push origin --all
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   ! [remote rejected] main -> main (hooks failed:
    limit_submodule_edits for *: Commit creates or edits submodules at the following paths: (glob)
      - submodule_path
    If you did mean to do this, add the following lines to your commit message:
    @update-submodule: submodule_path
  
  For more information about hooks and bypassing, refer https://fburl.com/wiki/mb4wtk1j)
  error: failed to push some refs to 'https://localhost:$LOCAL_PORT/repos/git/ro/repo.git'
  [1]
#endif

#if with-markers-disallowed
  $ git push origin --all
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   ! [remote rejected] main -> main (hooks failed:
    limit_submodule_edits for *: Commit creates or edits submodules at the following paths: (glob)
      - submodule_path
  
  For more information about hooks and bypassing, refer https://fburl.com/wiki/mb4wtk1j)
  error: failed to push some refs to 'https://localhost:$LOCAL_PORT/repos/git/ro/repo.git'
  [1]
#endif

# Change the commit message and try to push with the marker containing a wrong path.
  $ git commit --amend -qm "@update-submodule: wrong_path"
#if with-markers-allowed
  $ git push origin --all
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   ! [remote rejected] main -> main (hooks failed:
    limit_submodule_edits for *: Commit creates or edits submodules at the following paths: (glob)
      - submodule_path
    If you did mean to do this, add the following lines to your commit message:
    @update-submodule: submodule_path
  
  For more information about hooks and bypassing, refer https://fburl.com/wiki/mb4wtk1j)
  error: failed to push some refs to 'https://localhost:$LOCAL_PORT/repos/git/ro/repo.git'
  [1]
#endif

#if with-new-submodules-disallowed
  $ git push origin --all
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   ! [remote rejected] main -> main (hooks failed:
    limit_submodule_edits for *: Commit creates or edits submodules at the following paths: (glob)
      - submodule_path
    If you did mean to do this, add the following lines to your commit message:
    @update-submodule: submodule_path
  
  For more information about hooks and bypassing, refer https://fburl.com/wiki/mb4wtk1j)
  error: failed to push some refs to 'https://localhost:$LOCAL_PORT/repos/git/ro/repo.git'
  [1]
#endif

#if with-markers-disallowed
  $ git push origin --all
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   ! [remote rejected] main -> main (hooks failed:
    limit_submodule_edits for *: Commit creates or edits submodules at the following paths: (glob)
      - submodule_path
  
  For more information about hooks and bypassing, refer https://fburl.com/wiki/mb4wtk1j)
  error: failed to push some refs to 'https://localhost:$LOCAL_PORT/repos/git/ro/repo.git'
  [1]
#endif

# Change the commit message and try to push with the marker containing the path.
  $ git commit --amend -qm "@update-submodule: submodule_path rest of the commit message"
#if with-markers-allowed
  $ git push origin --all
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
     *..*  main -> main (glob)
#endif

#if with-new-submodules-disallowed
  $ git push origin --all
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   ! [remote rejected] main -> main (hooks failed:
    limit_submodule_edits for *: Commit creates submodules at the following paths: (glob)
      - submodule_path
    This is disallowed even with correct markers in this repository.
  
  For more information about hooks and bypassing, refer https://fburl.com/wiki/mb4wtk1j)
  error: failed to push some refs to 'https://localhost:$LOCAL_PORT/repos/git/ro/repo.git'
  [1]
  $ git -c http.extraHeader="x-git-allow-new-submodules: 1" push origin --all
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
     *..*  main -> main (glob)
#endif

#if with-markers-disallowed
  $ git push origin --all
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   ! [remote rejected] main -> main (hooks failed:
    limit_submodule_edits for *: Commit creates or edits submodules at the following paths: (glob)
      - submodule_path
  
  For more information about hooks and bypassing, refer https://fburl.com/wiki/mb4wtk1j)
  error: failed to push some refs to 'https://localhost:$LOCAL_PORT/repos/git/ro/repo.git'
  [1]
#endif

# Add/Edit multiple submodules in a commit and test pushing it.
  $ git submodule add "$GIT_REPO_SUBMODULE" another_submodule_path
  Cloning into '$TESTTMP/repo/another_submodule_path'...
  done.
  $ cd submodule_path
  $ touch file
  $ git add .
  $ git commit -qam "Commit adding file changes in existing submodule"
  $ cd ..
  $ git add .
  $ git commit -qam "Commit with adds/edits across multiple submodules"
#if with-markers-allowed
  $ git push origin --all
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   ! [remote rejected] main -> main (hooks failed:
    limit_submodule_edits for *: Commit creates or edits submodules at the following paths: (glob)
      - another_submodule_path
      - submodule_path
    If you did mean to do this, add the following lines to your commit message:
    @update-submodule: another_submodule_path
    @update-submodule: submodule_path
  
  For more information about hooks and bypassing, refer https://fburl.com/wiki/mb4wtk1j)
  error: failed to push some refs to 'https://localhost:$LOCAL_PORT/repos/git/ro/repo.git'
  [1]
#endif

#if with-new-submodules-disallowed
  $ git push origin --all
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   ! [remote rejected] main -> main (hooks failed:
    limit_submodule_edits for *: Commit creates or edits submodules at the following paths: (glob)
      - another_submodule_path
      - submodule_path
    If you did mean to do this, add the following lines to your commit message:
    @update-submodule: another_submodule_path
    @update-submodule: submodule_path
  
  For more information about hooks and bypassing, refer https://fburl.com/wiki/mb4wtk1j)
  error: failed to push some refs to 'https://localhost:$LOCAL_PORT/repos/git/ro/repo.git'
  [1]
#endif

#if with-markers-disallowed
  $ git push origin --all
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   ! [remote rejected] main -> main (hooks failed:
    limit_submodule_edits for *: Commit creates or edits submodules at the following paths: (glob)
      - another_submodule_path
      - submodule_path
    limit_submodule_edits for *: Commit creates or edits submodules at the following paths: (glob)
      - submodule_path
  
  For more information about hooks and bypassing, refer https://fburl.com/wiki/mb4wtk1j)
  error: failed to push some refs to 'https://localhost:$LOCAL_PORT/repos/git/ro/repo.git'
  [1]
#endif

# Change the commit message and try to push with the markers containing a wrong path.
  $ git commit --amend -qm "@update-submodule: submodule_path" -m "@update-submodule: wrong_path rest of the commit message"
#if with-markers-allowed
  $ git push origin --all
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   ! [remote rejected] main -> main (hooks failed:
    limit_submodule_edits for *: Commit creates or edits submodules at the following paths: (glob)
      - another_submodule_path
    If you did mean to do this, add the following lines to your commit message:
    @update-submodule: another_submodule_path
  
  For more information about hooks and bypassing, refer https://fburl.com/wiki/mb4wtk1j)
  error: failed to push some refs to 'https://localhost:$LOCAL_PORT/repos/git/ro/repo.git'
  [1]
#endif

#if with-new-submodules-disallowed
  $ git push origin --all
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   ! [remote rejected] main -> main (hooks failed:
    limit_submodule_edits for *: Commit creates or edits submodules at the following paths: (glob)
      - another_submodule_path
    If you did mean to do this, add the following lines to your commit message:
    @update-submodule: another_submodule_path
  
  For more information about hooks and bypassing, refer https://fburl.com/wiki/mb4wtk1j)
  error: failed to push some refs to 'https://localhost:$LOCAL_PORT/repos/git/ro/repo.git'
  [1]
#endif

#if with-markers-disallowed
  $ git push origin --all
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   ! [remote rejected] main -> main (hooks failed:
    limit_submodule_edits for *: Commit creates or edits submodules at the following paths: (glob)
      - another_submodule_path
      - submodule_path
    limit_submodule_edits for *: Commit creates or edits submodules at the following paths: (glob)
      - submodule_path
  
  For more information about hooks and bypassing, refer https://fburl.com/wiki/mb4wtk1j)
  error: failed to push some refs to 'https://localhost:$LOCAL_PORT/repos/git/ro/repo.git'
  [1]
#endif

# Change the commit message and try to push with the markers containing correct paths.
  $ git commit --amend -qm "@update-submodule: submodule_path" -m "@update-submodule: another_submodule_path rest of the commit message"
#if with-markers-allowed
  $ git push origin --all
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
     *..*  main -> main (glob)
#endif

#if with-new-submodules-disallowed
  $ git push origin --all
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   ! [remote rejected] main -> main (hooks failed:
    limit_submodule_edits for *: Commit creates submodules at the following paths: (glob)
      - another_submodule_path
    This is disallowed even with correct markers in this repository.
  
  For more information about hooks and bypassing, refer https://fburl.com/wiki/mb4wtk1j)
  error: failed to push some refs to 'https://localhost:$LOCAL_PORT/repos/git/ro/repo.git'
  [1]
  $ git -c http.extraHeader="x-git-allow-new-submodules: 1" push origin --all
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
     *..*  main -> main (glob)

# Also test that exclusively modifying existing submodules works.
  $ cd submodule_path
  $ touch new_file
  $ git add .
  $ git commit -qam "Commit adding file changes in first existing submodule"
  $ cd ../another_submodule_path
  $ touch another_new_file
  $ git add .
  $ git commit -qam "Commit adding file changes in second existing submodule"
  $ cd ..
  $ git add .
  $ git commit -qam "Commit with only edits across existing submodules"

# Expected to fail since the required markers are missing.
  $ git push origin --all
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   ! [remote rejected] main -> main (hooks failed:
    limit_submodule_edits for *: Commit creates or edits submodules at the following paths: (glob)
      - another_submodule_path
      - submodule_path
    If you did mean to do this, add the following lines to your commit message:
    @update-submodule: another_submodule_path
    @update-submodule: submodule_path
  
  For more information about hooks and bypassing, refer https://fburl.com/wiki/mb4wtk1j)
  error: failed to push some refs to 'https://localhost:$LOCAL_PORT/repos/git/ro/repo.git'
  [1]
  $ git commit --amend -qm "@update-submodule: submodule_path" -m "@update-submodule: another_submodule_path rest of the commit message"

# Should succeed now since we now have the expected markers.
  $ git push origin --all
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
     *..*  main -> main (glob)
#endif

#if with-markers-disallowed
  $ git push origin --all
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   ! [remote rejected] main -> main (hooks failed:
    limit_submodule_edits for *: Commit creates or edits submodules at the following paths: (glob)
      - another_submodule_path
      - submodule_path
    limit_submodule_edits for *: Commit creates or edits submodules at the following paths: (glob)
      - submodule_path
  
  For more information about hooks and bypassing, refer https://fburl.com/wiki/mb4wtk1j)
  error: failed to push some refs to 'https://localhost:$LOCAL_PORT/repos/git/ro/repo.git'
  [1]
#endif
