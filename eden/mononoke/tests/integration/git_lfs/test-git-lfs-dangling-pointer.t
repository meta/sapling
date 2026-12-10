# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible
#require git

A pointer to LFS content that is not in the repo's filestore is rejected. The
client uploads its LFS file to another repo, legacy_lfs, standing in for an
LFS server outside Mononoke; the git server reads pointers' contents only
from the repo's own filestore.
  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo repo --git
  created repo repo (id 1)
  $ monolode create-repo legacy_lfs --git
  created repo legacy_lfs (id 2)
  $ monolode config set -R repo repo_config.git_configs.git_lfs_interpret_pointers=true
  set repo_config.git_configs.git_lfs_interpret_pointers in the RepoSpec for repo
  $ testtool_drawdag -R repo --derive-all << EOF
  > A-B-C
  > # bookmark: C heads/main
  > EOF
  A=aa53d24251ff3f54b1b2c29ae02826701b2abeb0079f1bb13b8434b54cd87675
  B=f8c75e41a0c4d29281df765f39de47bca1dcadfdc55ada4ccc2f6df567201658
  C=e32a1e342cdb1e38e88466b4c1a01ae9f410024017aa21dc0a1c5da6b3963bf2
  $ monolode start lfs git
  lfs server is up at * (pid *) (glob)
  git server is up at * (pid *) (glob)

  $ monolode clone repo repo 2>/dev/null
  $ cd repo
  $ git lfs install --local > /dev/null
  $ git config --local lfs.url "http://localhost:$(monolode port lfs)/legacy_lfs"
  $ echo "contents of LFS file that will be uploaded to legacy server" > large_file
  $ git lfs track large_file
  Tracking "large_file"
  $ git add .gitattributes large_file
  $ git commit -aqm "new LFS change"
  $ git push -q
  Uploading LFS objects: 100% (1/1), 60 B | * done. (glob) (?)
  error: remote unpack failed: LFS files missing in Git LFS server. Please upload before pushing. Error:
   find_file_changes
  
  Caused by:
      LFS object sha256:acf1e132a0104ccc9477f3255882466443c5ea4486e9255e994fcd8bf1e0c754 not found in internal filestore
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   ! [remote rejected] main -> main (LFS files missing in Git LFS server. Please upload before pushing. Error:
   find_file_changes
  
  Caused by:
      LFS object sha256:acf1e132a0104ccc9477f3255882466443c5ea4486e9255e994fcd8bf1e0c754 not found in internal filestore)
  error: failed to push some refs to 'https://localhost:$LOCAL_PORT/repos/git/ro/repo.git'
  [1]

The bookmark did not move
  $ admin fetch -R repo -B heads/main
  BonsaiChangesetId: e32a1e342cdb1e38e88466b4c1a01ae9f410024017aa21dc0a1c5da6b3963bf2
  Author: author
  Message: C
  FileChanges:
  	 ADDED/MODIFIED: C 896ad5879a5df0403bfc93fc96507ad9c93b31b11f3d0fa05445da7918241e5d
  
