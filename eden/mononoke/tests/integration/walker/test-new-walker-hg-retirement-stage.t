# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

  $ . "${TEST_FIXTURES}/library.sh"

  $ setup_common_config "blob_files"
  $ testtool_drawdag -R repo --derive-all << EOF
  > B
  > |
  > A
  > # bookmark: B master_bookmark
  > EOF
  A=aa53d24251ff3f54b1b2c29ae02826701b2abeb0079f1bb13b8434b54cd87675
  B=f8c75e41a0c4d29281df765f39de47bca1dcadfdc55ada4ccc2f6df567201658

While Hg manifests are written (stages 0 and 1), the walk steps from Hg changesets into Hg manifests and the Hg file data behind them.
  $ mononoke_walker scrub -q -b master_bookmark -I deep -i bonsai -i hg -i BonsaiHgMapping 2>&1 | grep -vE "(Bytes|Walked)/s"
  [INFO] Walking edge types [BonsaiHgMappingToHgChangesetViaBonsai, BookmarkToChangeset, ChangesetToBonsaiHgMapping, ChangesetToBonsaiParent, HgBonsaiMappingToChangeset, HgChangesetToHgManifest, HgChangesetToHgManifestFileNode, HgChangesetToHgParent, HgChangesetViaBonsaiToHgChangeset, HgFileNodeToHgCopyfromFileNode, HgFileNodeToHgParentFileNode, HgFileNodeToLinkedHgBonsaiMapping, HgFileNodeToLinkedHgChangeset, HgManifestFileNodeToHgCopyfromFileNode, HgManifestFileNodeToHgParentFileNode, HgManifestFileNodeToLinkedHgBonsaiMapping, HgManifestFileNodeToLinkedHgChangeset, HgManifestToChildHgManifest, HgManifestToHgFileEnvelope, HgManifestToHgFileNode]
  [INFO] Walking node types [BonsaiHgMapping, Bookmark, Changeset, HgBonsaiMapping, HgChangeset, HgChangesetViaBonsai, HgFileEnvelope, HgFileNode, HgManifest, HgManifestFileNode]
  [INFO] [walker scrub{repo=repo}] Seen,Loaded: 19,19

  $ merge_just_knobs <<EOF
  > {"ints": {"scm/mononoke:hgmanifest_retirement_stage": 1}}
  > EOF
  $ mononoke_walker scrub -q -b master_bookmark -I deep -i bonsai -i hg -i BonsaiHgMapping 2>&1 | grep -vE "(Bytes|Walked)/s"
  [INFO] Walking edge types [BonsaiHgMappingToHgChangesetViaBonsai, BookmarkToChangeset, ChangesetToBonsaiHgMapping, ChangesetToBonsaiParent, HgBonsaiMappingToChangeset, HgChangesetToHgManifest, HgChangesetToHgManifestFileNode, HgChangesetToHgParent, HgChangesetViaBonsaiToHgChangeset, HgFileNodeToHgCopyfromFileNode, HgFileNodeToHgParentFileNode, HgFileNodeToLinkedHgBonsaiMapping, HgFileNodeToLinkedHgChangeset, HgManifestFileNodeToHgCopyfromFileNode, HgManifestFileNodeToHgParentFileNode, HgManifestFileNodeToLinkedHgBonsaiMapping, HgManifestFileNodeToLinkedHgChangeset, HgManifestToChildHgManifest, HgManifestToHgFileEnvelope, HgManifestToHgFileNode]
  [INFO] Walking node types [BonsaiHgMapping, Bookmark, Changeset, HgBonsaiMapping, HgChangeset, HgChangesetViaBonsai, HgFileEnvelope, HgFileNode, HgManifest, HgManifestFileNode]
  [INFO] [walker scrub{repo=repo}] Seen,Loaded: 19,19

At stage 2 new commits have no Hg manifests, so the walk no longer steps into them; Hg changesets are still walked. The commits' Hg manifests, and the Hg file
envelopes and filenodes reached only through them, are no longer visited.
  $ merge_just_knobs <<EOF
  > {"ints": {"scm/mononoke:hgmanifest_retirement_stage": 2}}
  > EOF
  $ mononoke_walker scrub -q -b master_bookmark -I deep -i bonsai -i hg -i BonsaiHgMapping 2>&1 | grep -vE "(Bytes|Walked)/s"
  [INFO] Walking edge types [BonsaiHgMappingToHgChangesetViaBonsai, BookmarkToChangeset, ChangesetToBonsaiHgMapping, ChangesetToBonsaiParent, HgBonsaiMappingToChangeset, HgChangesetToHgManifest, HgChangesetToHgManifestFileNode, HgChangesetToHgParent, HgChangesetViaBonsaiToHgChangeset, HgFileNodeToHgCopyfromFileNode, HgFileNodeToHgParentFileNode, HgFileNodeToLinkedHgBonsaiMapping, HgFileNodeToLinkedHgChangeset, HgManifestFileNodeToHgCopyfromFileNode, HgManifestFileNodeToHgParentFileNode, HgManifestFileNodeToLinkedHgBonsaiMapping, HgManifestFileNodeToLinkedHgChangeset, HgManifestToChildHgManifest, HgManifestToHgFileEnvelope, HgManifestToHgFileNode]
  [INFO] Walking node types [BonsaiHgMapping, Bookmark, Changeset, HgBonsaiMapping, HgChangeset, HgChangesetViaBonsai, HgFileEnvelope, HgFileNode, HgManifest, HgManifestFileNode]
  [INFO] [walker scrub{repo=repo}] Seen,Loaded: 13,13

A walk that does not include Hg manifests does not read the stage, so an invalid stage only fails walks of Hg data.
  $ merge_just_knobs <<EOF
  > {"ints": {"scm/mononoke:hgmanifest_retirement_stage": 3}}
  > EOF
  $ mononoke_walker scrub -q -b master_bookmark -I deep -i bonsai 2>&1 | grep -vE "(Bytes|Walked)/s"
  [INFO] Walking edge types [BookmarkToChangeset, ChangesetToBonsaiParent]
  [INFO] Walking node types [Bookmark, Changeset]
  [INFO] [walker scrub{repo=repo}] Seen,Loaded: 3,3
  $ mononoke_walker scrub -q -b master_bookmark -I deep -i bonsai -i hg -i BonsaiHgMapping 2>&1 | grep -vE "(Bytes|Walked)/s" | grep -i stage
  [ERROR] Execution error: scm/mononoke:hgmanifest_retirement_stage is 3 for repo repo, but must be 0, 1 or 2
