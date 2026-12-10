# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible
#require git

#include "lib-gitimport.t"
#include "lib-gitimport-lfs.t"

Git Import
  $ gitimport -R repo "$GIT_REPO_SERVER" --generate-bookmarks --concurrency 100 full-repo
  [INFO] using repo "repo" repoid RepositoryId(1)
  [INFO] GitRepo:$TESTTMP/repo-git-server commit 3 of 3 - Oid:c13a0ad2 => Bid:63ca8c6f
  [INFO] Ref: "refs/heads/main": Some(ChangesetId(Blake2(63ca8c6ff5810be0626a3d9d84f08e39ff4236b6e9907cc2aeaaba73d520a0c7)))
  [INFO] Initializing repo: repo
  [INFO] Initialized repo: repo (1/1)
  [INFO] All repos initialized. It took: * seconds (glob)
  [INFO] Bookmark: "heads/main": ChangesetId(Blake2(63ca8c6ff5810be0626a3d9d84f08e39ff4236b6e9907cc2aeaaba73d520a0c7)) (created)

We store full file contents for non-LFS file
  $ admin fetch -R repo -B heads/main --path small_file
  File-Type: regular
  Size: 8
  Content-Id: 5db7cda483f4d35a023d447b8210bd317497193813e9b7ac57268f525277b509
  Sha1: 0e3f29f5c494f653810955ad72d4088f0f62d605
  Sha256: ccaba61b859c0ee7795000dc193cd6db5d0da5a9d13ba1575d9a2fc19d897f85
  Git-Sha1: 8910fc3d7dae273e6ffd1d3982af8dfc418af416
  
  sml fle
  


We store just LFS pointer for LFS file
  $ admin fetch -R repo -B heads/main --path large_file
  File-Type: regular
  Size: 127
  Content-Id: 46eb1ec21f0a347eb1397b55b6b9bc3cd5a39bf5898728251c25679f987fff57
  Sha1: 28098964e2048ca070d8c2757a4e9c01afb9e41c
  Sha256: e2a71699d1a7ca82bedf1e6bb3dbf2dee6df52915e14dc9570b0d67be5edba0f
  Git-Sha1: 1ab2b3357e304fef596198d92807d8d7e3580f0d
  
  version https://git-lfs.github.com/spec/v1
  oid sha256:6c54a4de10537e482e9f91281fb85ab614e0e0f62307047f9b9f3ccea2de8204
  size 20
  



  $ admin fetch -R repo -B heads/main --path large_file_non_canonical_pointer
  File-Type: regular
  Size: 126
  Content-Id: 0356a836e448b746fa1f83ebdfd27d039bdf6038168d4fdba6074633d1af82a4
  Sha1: c01078d0f4d7be474be6c1982f2abe6201b1a4ab
  Sha256: a396b1cb6b7e92d48f36d29002457e78b2ecc152ef93781cf8413f7bd4f1766e
  Git-Sha1: b3b0ae11c81c2e19a9cdbf4c89e878dd463081cb
  
  version https://hawser.github.com/spec/v1
  oid sha256:6c54a4de10537e482e9f91281fb85ab614e0e0f62307047f9b9f3ccea2de8204
  size 20
  


This repo has just 3 file content blobs stored (small + two LFS pointers)
  $ ls "$MONOLODE_DIR"/data/blobs/blobs | grep "^blob-repo0001.content.blake2"
  blob-repo0001.content.blake2.0356a836e448b746fa1f83ebdfd27d039bdf6038168d4fdba6074633d1af82a4
  blob-repo0001.content.blake2.46eb1ec21f0a347eb1397b55b6b9bc3cd5a39bf5898728251c25679f987fff57
  blob-repo0001.content.blake2.5db7cda483f4d35a023d447b8210bd317497193813e9b7ac57268f525277b509

The actual file content is not uploaded to the repo (this is the hash from pointer)
  $ admin filestore -R repo fetch  --content-sha256 6c54a4de10537e482e9f91281fb85ab614e0e0f62307047f9b9f3ccea2de8204
  Error: Content not found
  [1]

But it's still available on legacy_lfs
  $ admin filestore -R legacy_lfs fetch --content-sha256 6c54a4de10537e482e9f91281fb85ab614e0e0f62307047f9b9f3ccea2de8204
  laaaaaaaaaarge file

Show that we still have all the original git objects
  $ BUNDLE_PATH="${TESTTMP}/repo_bundle.bundle"
  $ GIT_REPO_FROM_BUNDLE="${TESTTMP}/repo-git-from-bundle"
  $ admin git-bundle create from-repo -R repo --output-location "$BUNDLE_PATH"
  $ git clone "$BUNDLE_PATH" "$GIT_REPO_FROM_BUNDLE"
  Cloning into '$TESTTMP/repo-git-from-bundle'...

  $ admin filestore -R repo fetch --content-git-sha1 8910fc3d7dae273e6ffd1d3982af8dfc418af416
  sml fle

  $ admin filestore -R repo fetch --content-git-sha1 1ab2b3357e304fef596198d92807d8d7e3580f0d
  version https://git-lfs.github.com/spec/v1
  oid sha256:6c54a4de10537e482e9f91281fb85ab614e0e0f62307047f9b9f3ccea2de8204
  size 20
