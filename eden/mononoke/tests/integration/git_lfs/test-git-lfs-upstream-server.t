# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible
#require git

The git server fetches the LFS contents it lacks from an upstream LFS server.
A second repo, legacy_lfs, on the deployment's LFS server stands in for it.
  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo repo --git
  created repo repo (id 1)
  $ monolode create-repo legacy_lfs --hg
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
  $ monolode start lfs
  lfs server is up at * (pid *) (glob)
  $ LEGACY_LFS_URL="http://localhost:$(monolode port lfs)/legacy_lfs"

Start the git server with legacy_lfs as its upstream LFS server
  $ monolode start git -- --upstream-lfs-server "$LEGACY_LFS_URL/download_sha256"
  git server is up at * (pid *) (glob)

Push an LFS file whose contents go to the legacy server only: they end up in
Mononoke anyway
  $ git lfs install > /dev/null
  $ monolode clone repo repo 2>/dev/null
  $ cd repo
  $ git config --local lfs.url "$LEGACY_LFS_URL"
  $ git config --local http.extraHeader 'x-client-info: {"request_info": {"entry_point": "CurlTest", "correlator": "test"}}'
  $ echo "contents of LFS file that will be uploaded to legacy server" > large_file
  $ git lfs track large_file
  Tracking "large_file"
  $ git add .gitattributes large_file
  $ git commit -aqm "new LFS change"
  $ git push -q origin main > /dev/null 2>&1
  $ admin fetch -R repo -B heads/main
  BonsaiChangesetId: * (glob)
  Author: mononoke <mononoke@mononoke>
  Message: new LFS change
  
  FileChanges:
  	 ADDED/MODIFIED: .gitattributes 9c803b34f20a6e774db43175832c29c0ec5bc08ab09329f63c619cb03a6ebb7b
  	 ADDED/MODIFIED (LFS): large_file 978e55f6ff83794e598f13fb0f4f30bca32dd1dda8b57df5983a4dba00cc7ef2
  
  $ admin filestore -R repo fetch --content-id 978e55f6ff83794e598f13fb0f4f30bca32dd1dda8b57df5983a4dba00cc7ef2
  contents of LFS file that will be uploaded to legacy server

A restart keeps the upstream LFS server
  $ monolode restart git
  git server stopped
  git server is up at * (pid *) (glob)
  $ cat "$MONOLODE_DIR/run/git.args"
  ["--upstream-lfs-server","http://localhost:*/legacy_lfs/download_sha256"] (glob)
