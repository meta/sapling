# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible

Set up a local deployment with one repo.
  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo repo --hg
  created repo repo (id 1)

Start up SaplingRemoteAPI server.
  $ monolode start slapi
  slapi server is up at * (pid *) (glob)
  $ sl clone -q mono:repo repo
  $ cd repo

Upload file contents, then prepare a bubble and upload into it.
  $ sl debugapi -e uploadfilecontents -i '[({"Sha1":"03cfd743661f07975fa2f1220c5194cbaff48451"}, b"abc\n")]'
  [{"data": {"id": {"AnyFileContentId": {"Sha1": bin("03cfd743661f07975fa2f1220c5194cbaff48451")}},
             "metadata": {"FileContentTokenMetadata": {"content_size": 4}},
             "bubble_id": None},
    "signature": {"signature": [102,
                                97,
                                107,
                                101,
                                116,
                                111,
                                107,
                                101,
                                110,
                                115,
                                105,
                                103,
                                110,
                                97,
                                116,
                                117,
                                114,
                                101]}}]

  $ sl debugapi -e ephemeralprepare -i None -i None
  {"bubble_id": 1,
   "expiration_timestamp": *} (glob)

  $ sl debugapi -e uploadfilecontents -i '[({"Sha1":"7b18d017f89f61cf17d47f92749ea6930a3f1deb"}, b"def\n")]' -i 1
  [{"data": {"id": {"AnyFileContentId": {"Sha1": bin("7b18d017f89f61cf17d47f92749ea6930a3f1deb")}},
             "metadata": {"FileContentTokenMetadata": {"content_size": 4}},
             "bubble_id": 1},
    "signature": {"signature": [102,
                                97,
                                107,
                                101,
                                116,
                                111,
                                107,
                                101,
                                110,
                                115,
                                105,
                                103,
                                110,
                                97,
                                116,
                                117,
                                114,
                                101]}}]

Check file in blobstores
  $ admin filestore -R repo verify --content-sha1 03cfd743661f07975fa2f1220c5194cbaff48451
  content_id: true
  sha1: true
  sha256: true
  git_sha1: true
  seeded_blake3: true
  $ admin filestore -R repo verify --content-sha1 7b18d017f89f61cf17d47f92749ea6930a3f1deb
  Error: Content not found
  [1]
  $ admin filestore -R repo verify --bubble-id 1 --content-sha1 7b18d017f89f61cf17d47f92749ea6930a3f1deb
  content_id: true
  sha1: true
  sha256: true
  git_sha1: true
  seeded_blake3: true
