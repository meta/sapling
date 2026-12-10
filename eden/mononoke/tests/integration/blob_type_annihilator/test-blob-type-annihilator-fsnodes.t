# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

  $ . "${TEST_FIXTURES}/library.sh"

A repo multiplexing two sqlblob components, with fsnodes and neighbouring
manifests derived:
  $ export MULTIPLEXED=1
  $ export PACK_BLOB=0
  $ ADDITIONAL_DERIVED_DATA="fsnodes content_manifests" setup_common_config "blob_sqlite"
  $ testtool_drawdag -R repo <<EOF
  > A-B
  > # modify: A "dir/f1" "one"
  > # modify: B "dir/f2" "two"
  > # bookmark: B main
  > EOF
  A=* (glob)
  B=* (glob)
  $ mononoke_admin derived-data -R repo derive -T unodes -T fsnodes -T content_manifests -B main

  $ keys() {
  >   for s in 0 1; do sqlite3 "$TESTTMP/blobstore/$1/blobs/shard_$s.sqlite" "SELECT id FROM data"; done | sort
  > }
  $ retired() {
  >   grep -E '^repo0000\.(fsnode|derived_root_fsnode)\.'
  > }
  $ neighbours() {
  >   grep -E '^repo0000\.(manifestunode|fileunode|contentmf|derived_root_contentmf|derived_root_unode_v2)\.' | sed -E 's/[0-9a-f]{64}/H/' | sort | uniq -c
  > }
  $ keys 0 | retired | sed -E 's/[0-9a-f]{64}/H/' | sort | uniq -c
        2 repo0000.derived_root_fsnode.H.pack
        4 repo0000.fsnode.blake2.H.pack
  $ keys 1 | retired | wc -l
  6
  $ keys 0 | neighbours | tee "$TESTTMP/neighbours.before"
        4 repo0000.contentmf.blake2.H.pack
        2 repo0000.derived_root_contentmf.H.pack
        2 repo0000.derived_root_unode_v2.H.pack
        4 repo0000.fileunode.blake2.H.pack
        4 repo0000.manifestunode.blake2.H.pack

Fsnodes are selected on their own; a root written under a mapping key prefix
matches no recipe:
  $ AAAA=$(printf 'a%.0s' $(seq 64))
  $ blob_type_annihilator check-key --retired-type fsnodes "repo0000.fsnode.blake2.$AAAA" "repo0000.derived_root_fsnode.$AAAA.pack" "repo0000.derived_root_fsnode.r5.$AAAA" "repo0000.contentmf.blake2.$AAAA"
  selected repo0000.fsnode.blake2.aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa: repo 0 recipe fsnode hash aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa (Plain)
  selected repo0000.derived_root_fsnode.aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.pack: repo 0 recipe derived_root_fsnode hash aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa (PackEnvelope)
  not selected repo0000.derived_root_fsnode.r5.aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa: matches no recipe
  not selected repo0000.contentmf.blake2.aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa: matches no recipe

Plan and inventory:
  $ blob_type_annihilator plan --state-dir "$TESTTMP/bta" --all-repos --retired-type fsnodes > "$TESTTMP/plan.out"
  $ C0=$(jq -r '.components[0].id' "$TESTTMP/bta/plan.json")
  $ C1=$(jq -r '.components[1].id' "$TESTTMP/bta/plan.json")
  $ DIGEST=$(jq -r '.digest' "$TESTTMP/bta/plan.json")
  $ named() {
  >   sed -E -e "s/$C0/C0/g" -e "s/$C1/C1/g" -e "s/$DIGEST/DIGEST/g" -e 's/verify-[0-9]+/verify-TIME/'
  > }
  $ bta() {
  >   blob_type_annihilator "$@" 2>&1 | named
  >   return "${PIPESTATUS[0]}"
  > }
  $ named < "$TESTTMP/plan.out" | head -2
  Plan DIGEST
  Retired types: fsnodes
  $ jq -c '.families' "$TESTTMP/bta/plan.json"
  ["fsnode.","derived_root_fsnode."]
  $ bta scan --state-dir "$TESTTMP/bta"
  component C0 repo 0 recipe fsnode: 16/16 partitions, 4 keys (plain 0, single 4, packed 0, unreadable 0), vanished 0, unknown 0, duplicates 0
  component C0 repo 0 recipe derived_root_fsnode: 16/16 partitions, 2 keys (plain 0, single 2, packed 0, unreadable 0), vanished 0, unknown 0, duplicates 0
  component C1 repo 0 recipe fsnode: 16/16 partitions, 4 keys (plain 4, single 0, packed 0, unreadable 0), vanished 0, unknown 0, duplicates 0
  component C1 repo 0 recipe derived_root_fsnode: 16/16 partitions, 2 keys (plain 2, single 0, packed 0, unreadable 0), vanished 0, unknown 0, duplicates 0
  0 cells hold no retired keys

Apply deletes the fsnodes and their root mappings, finds no mapping rows to
delete, and leaves unodes and content manifests untouched:
  $ bta apply --state-dir "$TESTTMP/bta" --confirm-plan-digest "$DIGEST"
  C0 repo 0: 0 pack tasks covering 0 packed aliases
  C1 repo 0: 0 pack tasks covering 0 packed aliases
  repo 0 metadata: 0 mapping rows deleted, 0 shared-cache entries evicted, 0 batches not invalidated, unapproved rows left {}
  component C0 repo 0 recipe fsnode: 16/16 partitions done; unlinked 4, already absent 0, failed 0, blocked 0, packed 0
  component C0 repo 0 recipe derived_root_fsnode: 16/16 partitions done; unlinked 2, already absent 0, failed 0, blocked 0, packed 0
  component C1 repo 0 recipe fsnode: 16/16 partitions done; unlinked 4, already absent 0, failed 0, blocked 0, packed 0
  component C1 repo 0 recipe derived_root_fsnode: 16/16 partitions done; unlinked 2, already absent 0, failed 0, blocked 0, packed 0
  0 cells had nothing to delete
  repo 0 final metadata pass: 0 mapping rows deleted, 0 shared-cache entries evicted again
  $ keys 0 | retired | wc -l
  0
  $ keys 1 | retired | wc -l
  0
  $ keys 0 | neighbours | diff "$TESTTMP/neighbours.before" - && echo unchanged
  unchanged
  $ bta verify --state-dir "$TESTTMP/bta" | grep -E '^(Cells|Metadata|  |Family|Verdict)'
  Cells: 4 checked, 0 not verified absent
  Metadata repo 0: clean; shared cache: {}
  Verdict: CompleteForCoveredScope

A root written again under a mapping key prefix is reported as an unknown key
of the fsnode root family:
  $ echo value > "$TESTTMP/value"
  $ mononoke_admin blobstore -R repo upload --key "derived_root_fsnode.r5.$AAAA" --value-file "$TESTTMP/value" > /dev/null
  $ bta verify --state-dir "$TESTTMP/bta" | grep -E '^(Cells|Metadata|  |Family|Verdict)'
  Cells: 4 checked, 0 not verified absent
  Family derived_root_fsnode. in C0 repo 0: 0 registered keys, 1 unknown keys
    unknown key repo0000.derived_root_fsnode.r5.aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.pack
  Family derived_root_fsnode. in C1 repo 0: 0 registered keys, 1 unknown keys
    unknown key repo0000.derived_root_fsnode.r5.aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
  Metadata repo 0: clean; shared cache: {}
  Verdict: Incomplete
