# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

  $ . "${TEST_FIXTURES}/library.sh"
  $ . "${TEST_FIXTURES}/library-snapshot.sh"

The blob TTL rollout knob passes:
  $ merge_just_knobs <<EOF
  > {"bools": {"scm/mononoke:ephemeral_store_blob_ttl_rollout": true}}
  > EOF

setup configuration
  $ base_snapshot_repo_setup client1
  A=20ca2a4749a439b459125ef0f6a4f26e88ee7538
  $ cd client1

The first snapshot uploads file_a into bubble 1:
  $ echo "a content" > file_a
  $ hg add file_a
  $ SL_LOG="edenapi::client=info" hg snapshot create
   INFO edenapi::client: Requesting lookup for 1 item(s)
   INFO edenapi::client: Preparing ephemeral bubble
   INFO edenapi::client: Created bubble 1
   INFO edenapi::client: Requesting lookup for 1 item(s)
   INFO edenapi::client: Received 0 token(s) from the lookup_batch request
   INFO edenapi::client: Requesting upload for */repo/upload/file/content_id/7f2364465500788cdc201a47df3f472d98e40e85f58174584c7b4dfc366e224d?content_size=10&bubble_id=1 (glob)
   INFO edenapi::client: Received 1 new token(s) from upload requests
   INFO edenapi::client: Requesting changeset upload
  snapshot: Snapshot created with id * (glob)
  0 files modified, 1 files added, 0 files removed, 0 files missing, 0 files untracked
  $ S1=$(HGPLAIN=1 hg snapshot latest)

The second snapshot gets bubble 2 and copies file_a from bubble 1 instead of
uploading it again:
  $ echo "b content" > file_b
  $ SL_LOG="edenapi::client=info" hg snapshot create
   INFO edenapi::client: Preparing ephemeral bubble
   INFO edenapi::client: Created bubble 2
   INFO edenapi::client: Requesting lookup for 2 item(s)
   INFO edenapi::client: Received 1 token(s) from the lookup_batch request
   INFO edenapi::client: Requesting upload for */repo/upload/file/content_id/d3e2284d1c599f59f79071b228b870f3344a98cff52456d0c1c3979c08ab6703?content_size=10&bubble_id=2 (glob)
   INFO edenapi::client: Received 1 new token(s) from upload requests
   INFO edenapi::client: Requesting changeset upload
  snapshot: Snapshot created with id * (glob)
  0 files modified, 1 files added, 0 files removed, 0 files missing, 1 files untracked
  $ S2=$(HGPLAIN=1 hg snapshot latest)
  $ [ -f "$TESTTMP/blobstore/blobs/blob-eph2.repo0000.content.blake2.7f2364465500788cdc201a47df3f472d98e40e85f58174584c7b4dfc366e224d" ] && echo "file_a copied into bubble 2"
  file_a copied into bubble 2
  $ ls "$TESTTMP/blobstore/blobs" | grep -c -- '-eph2\.repo0000\.content\.'
  2

Both files of the second snapshot read back:
  $ hg snapshot update "$S2" --clean -q
  $ cat file_a
  a content
  $ cat file_b
  b content

A labelled snapshot also copies, uploads and reads back:
  $ echo "c content" > file_c
  $ SL_LOG="edenapi::client=info" hg snapshot create --labels keep
   INFO edenapi::client: Preparing ephemeral bubble
   INFO edenapi::client: Created bubble 3
   INFO edenapi::client: Requesting lookup for 3 item(s)
   INFO edenapi::client: Received 2 token(s) from the lookup_batch request
   INFO edenapi::client: Requesting upload for */repo/upload/file/content_id/fcf2612783e88fa449ffccb6c9e26cb12de53f1422f08f0f8077c44dccc30d2e?content_size=10&bubble_id=3 (glob)
   INFO edenapi::client: Received 1 new token(s) from upload requests
   INFO edenapi::client: Requesting changeset upload
  snapshot: Snapshot created with id * and labels keep (glob)
  0 files modified, 1 files added, 0 files removed, 0 files missing, 2 files untracked
  $ S3=$(HGPLAIN=1 hg snapshot latest)
  $ ls "$TESTTMP/blobstore/blobs" | grep -c -- '-eph3\.repo0000\.content\.'
  3
  $ hg snapshot update "$S1" --clean -q
  $ hg snapshot update "$S3" --clean -q
  $ cat file_a
  a content
  $ cat file_b
  b content
  $ cat file_c
  c content
