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
  $ monolode config set -R repo repo_config.git_configs.git_lfs_interpret_pointers=true
  set repo_config.git_configs.git_lfs_interpret_pointers in the RepoSpec for repo
  $ testtool_drawdag -R repo --derive-all <<'EOF'
  > A-B-C
  > # bookmark: C heads/main
  > EOF
  A=aa53d24251ff3f54b1b2c29ae02826701b2abeb0079f1bb13b8434b54cd87675
  B=f8c75e41a0c4d29281df765f39de47bca1dcadfdc55ada4ccc2f6df567201658
  C=e32a1e342cdb1e38e88466b4c1a01ae9f410024017aa21dc0a1c5da6b3963bf2
  $ monolode config set -R repo \
  >   'repo_config.hook_definitions={"missing_lfsconfig": {"options_json": "{}"}}' \
  >   'repo_config.bookmark_rules={"all": {"includes": [{"regex": ".*"}], "hooks": {"missing_lfsconfig": true}}}'
  set repo_config.hook_definitions in the RepoSpec for repo
  set repo_config.bookmark_rules in the RepoSpec for repo
  $ monolode start lfs
  lfs server is up at * (pid *) (glob)

# The LFS server hands out URLs for the address it listens on
  $ LFS_URL="http://localhost:$(monolode port lfs)/repo"
  $ monolode start git
  git server is up at * (pid *) (glob)
  $ git lfs install >/dev/null
  $ monolode clone repo repo -- --config "lfs.url=$LFS_URL" 2>/dev/null

# Push an LFS file without .lfsconfig in the repo. This should fail.
  $ cd repo
  $ echo "contents of LFS file" > large_file
  $ git lfs track large_file
  Tracking "large_file"
  $ git add .gitattributes large_file
  $ git commit -aqm "new LFS change"
  $ git push origin main
  Uploading LFS objects: 100% (1/1), 21 B | * B/s, done. (glob) (?)
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   ! [remote rejected] main -> main (hooks failed:
    missing_lfsconfig for e84519160f072f0df7003fd2d58eee8f3978cbfc: You need to add a properly defined .lfsconfig at the root directory of the repository prior to pushing.
  
  For more information about hooks and bypassing, refer https://fburl.com/wiki/mb4wtk1j)
  error: failed to push some refs to 'https://localhost:$LOCAL_PORT/repos/git/ro/repo.git'
  [1]

# Add lfsconfig file and push. This should succeed.
  $ echo "[section]"> .lfsconfig
  $ git add .lfsconfig
  $ git commit --amend -aqm "new LFS change with .lfsconfig"
  $ git push -q origin main
  Uploading LFS objects: 100% (1/1), 21 B | * B/s, done. (glob) (?)
  $ admin fetch -R repo -B heads/main
  BonsaiChangesetId: eee55374966fafd2b9d4ce9926480b3ccaf91e0c14793e328fd73839c3d09ee6
  Author: mononoke <mononoke@mononoke>
  Message: new LFS change with .lfsconfig
  
  FileChanges:
  	 ADDED/MODIFIED: .gitattributes 9c803b34f20a6e774db43175832c29c0ec5bc08ab09329f63c619cb03a6ebb7b
  	 ADDED/MODIFIED: .lfsconfig b6d78c0e31f537cc0367b8be3505d609a0dffd4713024110b8d37dade4321c10
  	 ADDED/MODIFIED (LFS): large_file 8e0180fe9674082d9e2367db7e1522a6655b7da83abadfcff0b47886f812e93e
  $ admin filestore -R repo fetch --content-id 8e0180fe9674082d9e2367db7e1522a6655b7da83abadfcff0b47886f812e93e
  contents of LFS file

# Add commit with regular file
  $ echo file > new_file
  $ git add new_file
  $ git commit -aqm "new commit with regular file"
  $ git push origin main
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
     be99e71..5262fd5  main -> main

# Add another LFS file
  $ echo "contents of another LFS file" > another_large_file
  $ git lfs track another_large_file
  Tracking "another_large_file"
  $ git add another_large_file
  $ git commit -aqm "new commit with another large file"
  $ git push origin main
  Uploading LFS objects: 100% (1/1), 29 B | * B/s, done. (glob) (?)
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
     5262fd5..5cc3b4a  main -> main

# Add a regular commit to the repo but through a new branch
  $ git checkout -b regular_branch
  Switched to a new branch 'regular_branch'
  $ echo "Just a regular file" > file.txt
  $ git add .
  $ git commit -qam "Just a regular commit"
  $ git push origin HEAD:refs/heads/regular_branch
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   * [new branch]      HEAD -> regular_branch
