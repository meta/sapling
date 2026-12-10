# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

Shared setup for the gitimport LFS tests, on top of lib-gitimport.t: an empty
repo, repo, to import into, and a second repo, legacy_lfs, whose LFS server
namespace stands in for an external LFS server. A bare git repo,
$GIT_REPO_SERVER, holds one ordinary file and two LFS files (one with a
non-canonical pointer), pushed from $GIT_REPO_CLIENT with their contents
uploaded to legacy_lfs.

  $ monolode create-repo repo --hg
  created repo repo (id 1)
  $ monolode create-repo legacy_lfs --hg
  created repo legacy_lfs (id 2)
  $ monolode start lfs
  lfs server is up at * (pid *) (glob)
  $ LEGACY_LFS_URL="http://localhost:$(monolode port lfs)/legacy_lfs"

  $ GIT_REPO_SERVER="$TESTTMP/repo-git-server"
  $ GIT_REPO_CLIENT="$TESTTMP/repo-git-client"
  $ git init -q --bare "$GIT_REPO_SERVER"
  $ git clone -q "$GIT_REPO_SERVER" "$GIT_REPO_CLIENT" 2> /dev/null
  $ cd "$GIT_REPO_CLIENT"
  $ echo "sml fle" > small_file
  $ git add small_file
  $ git commit -aqm "add small ile"
  $ git lfs install --local > /dev/null
  $ git config --local lfs.url "$LEGACY_LFS_URL"
  $ git config --local http.extraHeader 'x-client-info: {"request_info": {"entry_point": "CurlTest", "correlator": "test"}}'
  $ git lfs track large_file > /dev/null
  $ echo "laaaaaaaaaarge file" > large_file
  $ git add large_file
  $ git commit -aqm "add large file"
  $ cat > large_file_non_canonical_pointer <<EOF
  > version https://hawser.github.com/spec/v1
  > oid sha256:6c54a4de10537e482e9f91281fb85ab614e0e0f62307047f9b9f3ccea2de8204
  > size 20
  > EOF
  $ git add large_file_non_canonical_pointer
  $ git commit -aqm "add large file non canonical pointer"
  $ git lfs checkout > /dev/null 2>&1
  $ git push -q origin main > /dev/null 2>&1
  $ cd "$TESTTMP"

The LFS file's contents are on legacy_lfs.

  $ admin filestore -R legacy_lfs fetch --content-sha256 6c54a4de10537e482e9f91281fb85ab614e0e0f62307047f9b9f3ccea2de8204
  laaaaaaaaaarge file
