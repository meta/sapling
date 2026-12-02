/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::collections::HashMap;
use std::collections::HashSet;

use justknobs::test_helpers::JustKnobsInMemory;
use justknobs::test_helpers::KnobVal;
use justknobs::test_helpers::with_just_knobs;
use mercurial_types::HgNodeHash;
use mercurial_types::hgmanifest_retirement::HGMANIFEST_RETIREMENT_STAGE;
use mononoke_macros::mononoke;

use super::*;

fn edges_at_stage(stage: i64, edges: HashSet<EdgeType>) -> Result<HashSet<EdgeType>, Error> {
    walk_at_stage(stage, hg_node_types(), edges, vec![]).map(|(edges, _)| edges)
}

fn walk_at_stage(
    stage: i64,
    node_types: HashSet<NodeType>,
    edges: HashSet<EdgeType>,
    roots: Vec<OutgoingEdge>,
) -> Result<(HashSet<EdgeType>, Vec<OutgoingEdge>), Error> {
    with_just_knobs(
        JustKnobsInMemory::new(HashMap::from([(
            HGMANIFEST_RETIREMENT_STAGE.to_string(),
            KnobVal::Int(stage),
        )])),
        || skip_hg_manifests_once_unwritten(&node_types, edges, roots, "repo", true),
    )
}

fn hg_node_types() -> HashSet<NodeType> {
    HashSet::from([
        NodeType::HgChangeset,
        NodeType::HgManifest,
        NodeType::HgFileNode,
    ])
}

fn hg_edges() -> HashSet<EdgeType> {
    HashSet::from([
        EdgeType::HgChangesetToHgManifest,
        EdgeType::HgChangesetToHgParent,
        EdgeType::HgManifestToChildHgManifest,
    ])
}

fn hg_manifest_root() -> OutgoingEdge {
    OutgoingEdge::new(
        EdgeType::RootToHgManifest,
        Node::HgManifest(PathKey::new(
            HgManifestId::new(HgNodeHash::from_bytes(&[1; 20]).expect("20 bytes are a node hash")),
            WrappedPath::Root,
        )),
    )
}

#[mononoke::test]
fn test_hg_manifests_are_walked_while_written() -> Result<(), Error> {
    for stage in [0, 1] {
        assert_eq!(
            edges_at_stage(stage, hg_edges())?,
            hg_edges(),
            "at stage {stage} Hg manifests are still written, so the walk keeps every edge"
        );
    }
    Ok(())
}

#[mononoke::test]
fn test_hg_manifests_are_not_walked_at_stage_2() -> Result<(), Error> {
    let edges = edges_at_stage(2, hg_edges())?;

    assert_eq!(
        edges,
        HashSet::from([EdgeType::HgChangesetToHgParent]),
        "at stage 2 new commits have no Hg manifests, so the walk steps into none, but Hg \
         changesets are still written, so the walk still follows them"
    );
    Ok(())
}

#[mononoke::test]
fn test_walk_rooted_at_an_hg_manifest() -> Result<(), Error> {
    let edges = HashSet::from([EdgeType::HgManifestToChildHgManifest]);
    for (stage, walked) in [(1, true), (2, false)] {
        let (_, roots) = walk_at_stage(
            stage,
            hg_node_types(),
            edges.clone(),
            vec![hg_manifest_root()],
        )?;
        assert_eq!(
            !roots.is_empty(),
            walked,
            "a walk rooted at an Hg manifest starts there only while Hg manifests are written \
             (stage {stage})"
        );
    }
    Ok(())
}

#[mononoke::test]
fn test_invalid_stage_fails_only_walks_that_include_hg_manifests() {
    assert!(
        walk_at_stage(3, hg_node_types(), HashSet::new(), vec![hg_manifest_root()]).is_err(),
        "a stage other than 0, 1 or 2 is a misconfiguration, so a walk of Hg manifests fails \
         instead of guessing whether they exist"
    );
    assert!(
        walk_at_stage(
            3,
            HashSet::from([NodeType::Changeset]),
            HashSet::from([EdgeType::ChangesetToBonsaiParent]),
            vec![],
        )
        .is_ok(),
        "a walk that does not include Hg manifests does not read the stage"
    );
}
