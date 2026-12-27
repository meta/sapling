/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

use anyhow::Result;
use anyhow::anyhow;
use cloned::cloned;
use commit_graph_types::edges::EdgeType;
use commit_graph_types::segments::ChangesetSegment;
use commit_graph_types::segments::ChangesetSegmentFrontier;
use commit_graph_types::segments::ChangesetSegmentLocation;
use commit_graph_types::segments::ChangesetSegmentParent;
use commit_graph_types::segments::Location;
use commit_graph_types::storage::CommitGraphStorage;
use commit_graph_types::storage::Prefetch;
use commit_graph_types::storage::PrefetchTarget;
use context::CoreContext;
use futures::StreamExt;
use futures::TryStreamExt;
use futures::stream;
use futures::stream::BoxStream;
use futures_stats::TimedTryFutureExt;
use itertools::Itertools;
use itertools::sorted;
use mononoke_macros::mononoke;
use mononoke_types::ChangesetId;
use mononoke_types::FIRST_GENERATION;
use mononoke_types::Generation;
use smallvec::SmallVec;
use smallvec_v1::smallvec;
use tracing::debug;

use crate::CommitGraphOps;

/// A set that stores changeset ids and keeps track of all changesets
/// reachable from them by following skew binary ancestor edges.
#[derive(Default, Debug)]
struct SkewAncestorsSet<E: EdgeType> {
    changesets: BTreeMap<Generation, HashSet<ChangesetId>>,
    skew_ancestors: HashMap<ChangesetId, HashSet<ChangesetId>>,
    skew_ancestors_counts: HashMap<ChangesetId, usize>,
    _phantom: std::marker::PhantomData<E>,
}

impl<E: EdgeType> SkewAncestorsSet<E> {
    /// Add changesets to the set.
    pub async fn add(
        &mut self,
        ctx: &CoreContext,
        storage: &Arc<dyn CommitGraphStorage>,
        cs_ids: &[ChangesetId],
        base_generation: Generation,
    ) -> Result<()> {
        // Chunk the changesets into batches to avoid overloading storage.
        for cs_ids in cs_ids.chunks(500) {
            let edges = storage
                .fetch_many_edges(
                    ctx,
                    cs_ids,
                    Prefetch::for_exact_skip_tree_traversal(base_generation),
                )
                .await?;

            for (cs_id, fetched_edges) in edges {
                let mut cs_edges = fetched_edges.into_edges();
                if self
                    .changesets
                    .entry(cs_edges.node().generation::<E>())
                    .or_default()
                    .insert(cs_id)
                {
                    // if this changeset wasn't already present in the set, increment the count
                    // of all changesets reachable by following skew binary ancestors edges.
                    loop {
                        self.skew_ancestors
                            .entry(cs_id)
                            .or_default()
                            .insert(cs_edges.node().cs_id);
                        *self
                            .skew_ancestors_counts
                            .entry(cs_edges.node().cs_id)
                            .or_default() += 1;

                        match cs_edges.skip_tree_skew_ancestor::<E>() {
                            Some(skip_tree_skew_ancestor)
                                if skip_tree_skew_ancestor.generation::<E>() >= base_generation =>
                            {
                                cs_edges = storage
                                    .fetch_edges(ctx, skip_tree_skew_ancestor.cs_id)
                                    .await?;
                            }
                            _ => break,
                        }
                    }
                }
            }
        }

        Ok(())
    }

    /// Returns the highest generation of a changeset in the set,
    /// or None if the set is empty.
    pub fn highest_generation(&self) -> Option<Generation> {
        self.changesets
            .last_key_value()
            .map(|(generation, _)| *generation)
    }

    /// Returns whether the given changeset is reachable from any changeset
    /// in the set by following skew binary ancestor edges.
    pub fn contains_ancestor(&self, cs_id: ChangesetId) -> bool {
        self.skew_ancestors_counts
            .get(&cs_id)
            .is_some_and(|count| *count > 0)
    }

    /// Removes and returns the highest generation number from the set and all changesets
    /// having that generation number.
    pub fn pop_last(&mut self) -> Option<(Generation, HashSet<ChangesetId>)> {
        match self.changesets.pop_last() {
            Some((generation, cs_ids)) => {
                for cs_id in cs_ids.iter() {
                    if let Some(skew_ancestors) = self.skew_ancestors.get(cs_id) {
                        for skew_ancestor in skew_ancestors {
                            if let Some(skew_ancestor_count) =
                                self.skew_ancestors_counts.get_mut(skew_ancestor)
                            {
                                *skew_ancestor_count -= 1;
                            }
                        }
                    }
                }
                Some((generation, cs_ids))
            }
            None => None,
        }
    }
}

impl<E: EdgeType> CommitGraphOps<E> {
    /// Returns a frontier of segments from each of the given changesets to their
    /// corresponding merge ancestor.
    async fn segment_frontier(
        &self,
        ctx: &CoreContext,
        cs_ids: Vec<ChangesetId>,
    ) -> Result<ChangesetSegmentFrontier> {
        let mut frontier: ChangesetSegmentFrontier = Default::default();

        let all_edges = self
            .storage
            .fetch_many_edges(ctx, &cs_ids, Prefetch::None)
            .await?;

        for (cs_id, edges) in all_edges {
            let base = edges.merge_ancestor_or_root::<E>().unwrap_or(edges.node());
            frontier
                .segments
                .entry(base.generation::<E>())
                .or_default()
                .entry(base.cs_id)
                .or_default()
                .insert(cs_id);
        }

        Ok(frontier)
    }

    /// Lower a segment frontier to the specified target generation.
    async fn lower_segment_frontier(
        &self,
        ctx: &CoreContext,
        segment_frontier: &mut ChangesetSegmentFrontier,
        target_generation: Generation,
    ) -> Result<()> {
        loop {
            match segment_frontier.segments.last_key_value() {
                None => return Ok(()),
                Some((generation, _)) if *generation <= target_generation => return Ok(()),
                _ => {}
            }

            if let Some((_generation, segments)) = segment_frontier.segments.pop_last() {
                let segment_bases: Vec<_> = segments.into_keys().collect();
                let all_edges = self
                    .storage
                    .fetch_many_edges(ctx, &segment_bases, Prefetch::None)
                    .await?;

                let parents: Vec<_> = all_edges
                    .values()
                    .flat_map(|edges| edges.edges().parents::<E>().map(|node| node.cs_id))
                    .collect();

                let parent_edges = self
                    .storage
                    .fetch_many_edges(ctx, &parents, Prefetch::None)
                    .await?;

                for (cs_id, edges) in parent_edges {
                    let base = edges.merge_ancestor_or_root::<E>().unwrap_or(edges.node());
                    segment_frontier
                        .segments
                        .entry(base.generation::<E>())
                        .or_default()
                        .entry(base.cs_id)
                        .or_default()
                        .insert(cs_id);
                }
            }
        }
    }

    /// Given a list of changesets heads and another list of changesets common, all having
    /// their merge_ancestor pointing to base, returns a list of segments representing all
    /// ancestors of heads, excluding all ancestors of common, and a map of locations of
    /// parents within those segments.
    async fn disjoint_segments(
        &self,
        ctx: &CoreContext,
        base: ChangesetId,
        heads: Vec<ChangesetId>,
        common: Vec<ChangesetId>,
        base_generation: Generation,
    ) -> Result<(
        Vec<ChangesetSegment>,
        HashMap<ChangesetId, ChangesetSegmentLocation>,
    )> {
        let base_edges = self.storage.fetch_edges(ctx, base).await?;

        let mut heads_skew_ancestors_set: SkewAncestorsSet<E> = Default::default();
        let mut common_skew_ancestors_set: SkewAncestorsSet<E> = Default::default();

        futures::try_join!(
            heads_skew_ancestors_set.add(
                ctx,
                &self.storage,
                &heads,
                base_edges.node().generation::<E>()
            ),
            common_skew_ancestors_set.add(
                ctx,
                &self.storage,
                &common,
                base_edges.node().generation::<E>()
            ),
        )?;

        let mut locations: HashMap<_, _> = Default::default();

        #[derive(Copy, Clone, Debug)]
        enum Origin {
            Head {
                cs_id: ChangesetId,
                generation: Generation,
            },
            Common,
        }

        let mut frontier: BTreeMap<Generation, BTreeMap<ChangesetId, Origin>> = Default::default();
        let mut segments = vec![];

        loop {
            // Add the highest generation head changesets to the frontier, if there's
            // no changeset in the frontier or in common with a higher generation number.
            if let Some(heads_generation) = heads_skew_ancestors_set.highest_generation() {
                if frontier
                    .last_key_value()
                    .is_none_or(|(frontier_generation, _)| heads_generation >= *frontier_generation)
                    && common_skew_ancestors_set
                        .highest_generation()
                        .is_none_or(|common_generation| heads_generation >= common_generation)
                {
                    if let Some((generation, heads)) = heads_skew_ancestors_set.pop_last() {
                        for cs_id in heads {
                            let origin = frontier
                                .entry(generation)
                                .or_default()
                                .entry(cs_id)
                                .or_insert(Origin::Head { cs_id, generation });

                            // If the origin of this changeset in the frontier is a head,
                            // add a location for the changeset relative to the origin.
                            if let Origin::Head {
                                cs_id: origin_cs_id,
                                generation: origin_generation,
                            } = origin
                            {
                                locations.insert(
                                    cs_id,
                                    ChangesetSegmentLocation {
                                        head: *origin_cs_id,
                                        distance: origin_generation.value() - generation.value(),
                                    },
                                );
                            }
                        }
                    }
                }
            }

            // Add the highest generation common changesets to the frontier, if there's
            // no changeset in the frontier with a higher generation number.
            if let Some(common_generation) = common_skew_ancestors_set.highest_generation() {
                if frontier
                    .last_key_value()
                    .is_none_or(|(frontier_generation, _)| {
                        common_generation >= *frontier_generation
                    })
                {
                    if let Some((generation, common)) = common_skew_ancestors_set.pop_last() {
                        for cs_id in common {
                            frontier
                                .entry(generation)
                                .or_default()
                                .insert(cs_id, Origin::Common);

                            // Remove any location for the changeset since it's part of common.
                            locations.remove(&cs_id);
                        }
                    }
                }
            }

            match frontier.pop_last() {
                Some((_generation, last_changesets)) => {
                    let cs_ids: Vec<_> = last_changesets.keys().copied().collect();
                    let all_edges = self
                        .storage
                        .fetch_many_edges(
                            ctx,
                            &cs_ids,
                            Prefetch::for_exact_skip_tree_traversal(base_generation),
                        )
                        .await?;

                    // Try to lower the highest generation changesets in the frontier to their
                    // skew binary ancestors, and store any that can't be lowered in either
                    // blocked_heads or blocked_common.

                    let mut immediate_skew_ancestors_count: HashMap<ChangesetId, usize> =
                        Default::default();

                    for cs_id in last_changesets.keys() {
                        let edges = all_edges.get(cs_id).ok_or_else(|| {
                            anyhow!("Missing changeset edges in commit graph for {cs_id}")
                        })?;

                        if let Some(skew_ancestor) = edges.skip_tree_skew_ancestor::<E>() {
                            if skew_ancestor.generation::<E>()
                                >= base_edges.node().generation::<E>()
                                && !heads_skew_ancestors_set.contains_ancestor(skew_ancestor.cs_id)
                                && !common_skew_ancestors_set.contains_ancestor(skew_ancestor.cs_id)
                            {
                                *immediate_skew_ancestors_count
                                    .entry(skew_ancestor.cs_id)
                                    .or_default() += 1;
                            }
                        }
                    }

                    let mut blocked_heads = vec![];
                    let mut blocked_common = vec![];

                    for (cs_id, origin) in last_changesets.iter() {
                        let edges = all_edges.get(cs_id).ok_or_else(|| {
                            anyhow!("Missing changeset edges in commit graph for {cs_id}")
                        })?;

                        if let Some(skew_ancestor) = edges.skip_tree_skew_ancestor::<E>() {
                            if skew_ancestor.generation::<E>()
                                >= base_edges.node().generation::<E>()
                                && !heads_skew_ancestors_set.contains_ancestor(skew_ancestor.cs_id)
                                && !common_skew_ancestors_set.contains_ancestor(skew_ancestor.cs_id)
                                && immediate_skew_ancestors_count.get(&skew_ancestor.cs_id)
                                    == Some(&1)
                            {
                                frontier
                                    .entry(skew_ancestor.generation::<E>())
                                    .or_default()
                                    .insert(skew_ancestor.cs_id, *origin);
                                continue;
                            }
                        }

                        match origin {
                            Origin::Head {
                                cs_id: origin_cs_id,
                                generation: origin_generation,
                            } => blocked_heads.push((
                                *cs_id,
                                *origin_cs_id,
                                *origin_generation,
                                edges,
                            )),
                            Origin::Common => blocked_common.push((*cs_id, edges)),
                        }
                    }

                    // Lower all blocked common changesets to their immediate parent,
                    // if they are not already at the generation of the base.

                    for (_cs_id, edges) in blocked_common {
                        for parent in edges.parents::<E>() {
                            if parent.generation::<E>() >= base_edges.node().generation::<E>() {
                                frontier
                                    .entry(parent.generation::<E>())
                                    .or_default()
                                    .insert(parent.cs_id, Origin::Common);
                            }
                        }
                    }

                    // Try to lower all blocked head changesets to their immediate parent,
                    // producing a segment for any that can't be lowered due to being blocked
                    // by another changeset in the frontier or a common changeset.

                    for (cs_id, origin_cs_id, origin_generation, edges) in blocked_heads {
                        if edges.node().generation::<E>() == base_edges.node().generation::<E>() {
                            segments.push(ChangesetSegment {
                                head: origin_cs_id,
                                base: cs_id,
                                length: origin_generation.value()
                                    - edges.node().generation::<E>().value()
                                    + 1,
                                parents: edges
                                    .parents::<E>()
                                    .map(|parent| ChangesetSegmentParent {
                                        cs_id: parent.cs_id,
                                        location: None,
                                    })
                                    .collect(),
                            });
                            continue;
                        }

                        for parent in edges.parents::<E>() {
                            match (
                                frontier
                                    .get(&parent.generation::<E>())
                                    .and_then(|segments| segments.get(&parent.cs_id)),
                                common_skew_ancestors_set.contains_ancestor(parent.cs_id),
                            ) {
                                // Parent is contained in another segment that originates from one of the heads.
                                // Stop extending segment.
                                (
                                    Some(Origin::Head {
                                        cs_id: parent_segment_origin,
                                        generation: parent_segment_origin_generation,
                                    }),
                                    _,
                                ) => segments.push(ChangesetSegment {
                                    head: origin_cs_id,
                                    base: cs_id,
                                    length: origin_generation.value()
                                        - edges.node().generation::<E>().value()
                                        + 1,
                                    parents: smallvec![ChangesetSegmentParent {
                                        cs_id: parent.cs_id,
                                        location: Some(ChangesetSegmentLocation {
                                            head: *parent_segment_origin,
                                            distance: parent_segment_origin_generation.value()
                                                - parent.generation::<E>().value(),
                                        }),
                                    }],
                                }),
                                // Parent is an ancestor of common.
                                // Stop extending segment.
                                (Some(Origin::Common), _) | (_, true) => {
                                    segments.push(ChangesetSegment {
                                        head: origin_cs_id,
                                        base: cs_id,
                                        length: origin_generation.value()
                                            - edges.node().generation::<E>().value()
                                            + 1,
                                        parents: smallvec![ChangesetSegmentParent {
                                            cs_id: parent.cs_id,
                                            location: None,
                                        }],
                                    })
                                }
                                // Parent isn't contained in any other segment, and isn't an ancestor of common.
                                // Continue extending segment.
                                (None, false) => {
                                    frontier
                                        .entry(parent.generation::<E>())
                                        .or_default()
                                        .insert(
                                            parent.cs_id,
                                            Origin::Head {
                                                cs_id: origin_cs_id,
                                                generation: origin_generation,
                                            },
                                        );
                                }
                            }
                        }
                    }
                }
                None => break,
            }
        }

        Ok((segments, locations))
    }

    /// Returns a stream of expanded changeset segments representing all ancestors of heads,
    /// excluding all ancestors of commons.
    /// Each slice is contained within a segment (it represents a linear set of changesets)
    /// Each segment slice is no longer than `slice_size`
    /// The ordering of the output is topological, both for the stream and the Vec
    pub async fn ancestors_difference_segment_slices(
        &self,
        ctx: &CoreContext,
        heads: Vec<ChangesetId>,
        common: Vec<ChangesetId>,
        slice_size: u64,
    ) -> Result<BoxStream<'static, Result<Vec<ChangesetId>>>> {
        let (slices, _external_parents) = self
            .ancestors_difference_segment_slices_with_external_parents(
                ctx, heads, common, slice_size,
            )
            .await?;
        Ok(slices)
    }

    /// Like `ancestors_difference_segment_slices`, but also returns the external
    /// parents: segment parents outside all segments (i.e. in the `common` frontier).
    /// Callers can use these to detect monotonicity violations.
    pub async fn ancestors_difference_segment_slices_with_external_parents(
        &self,
        ctx: &CoreContext,
        heads: Vec<ChangesetId>,
        common: Vec<ChangesetId>,
        slice_size: u64,
    ) -> Result<(
        BoxStream<'static, Result<Vec<ChangesetId>>>,
        Vec<ChangesetId>,
    )> {
        cloned!(self as graph, ctx);
        let (slices_with_boundaries, external_parents) = graph
            .segmented_slice_ancestors_with_external_parents(&ctx, heads, common, slice_size)
            .await?;
        let slices = stream::iter(
            slices_with_boundaries
                .into_iter()
                .flat_map(|s| s.slice.segments),
        )
        .then(move |segment| {
            cloned!(graph, ctx);
            async move {
                Ok(graph
                    .range_stream(&ctx, segment.base, segment.head)
                    .await?
                    .collect::<Vec<_>>()
                    .await)
            }
        })
        .boxed();
        Ok((slices, external_parents))
    }

    /// Returns a list of segments representing all ancestors of heads, excluding
    /// all ancestors of common.
    pub async fn ancestors_difference_segments(
        &self,
        ctx: &CoreContext,
        heads: Vec<ChangesetId>,
        common: Vec<ChangesetId>,
    ) -> Result<Vec<ChangesetSegment>> {
        let (mut heads_segment_frontier, mut common_segment_frontier) = futures::try_join!(
            self.segment_frontier(ctx, heads),
            self.segment_frontier(ctx, common)
        )?;

        let (tx, mut rx) = tokio::sync::mpsc::channel(100);

        let segment_generation_handle = mononoke::spawn_task({
            cloned!(self as graph, ctx);
            async move {
                while let Some((generation, segments)) = heads_segment_frontier.segments.pop_last()
                {
                    graph
                        .lower_segment_frontier(&ctx, &mut common_segment_frontier, generation)
                        .await?;

                    let mut bases_not_reachable_from_common = vec![];

                    // Go through all the segment bases and calculate the disjoint segments rooted
                    // at each base, and for all bases not reachable from common, continue traversing
                    // the merge graph.

                    for (base, heads) in segments {
                        let common = match common_segment_frontier
                            .segments
                            .get(&generation)
                            .and_then(|segments| segments.get(&base))
                        {
                            Some(common_segments) => common_segments.iter().copied().collect(),
                            None => {
                                bases_not_reachable_from_common.push(base);
                                vec![]
                            }
                        };
                        tx.send(mononoke::spawn_task({
                            cloned!(graph, ctx);
                            async move {
                                graph
                                    .disjoint_segments(
                                        &ctx,
                                        base,
                                        heads.into_iter().collect(),
                                        common,
                                        generation,
                                    )
                                    .await
                            }
                        }))
                        .await?;
                    }

                    let all_edges = graph
                        .storage
                        .fetch_many_edges(&ctx, &bases_not_reachable_from_common, Prefetch::None)
                        .await?;

                    let parents: Vec<_> = all_edges
                        .values()
                        .flat_map(|edges| edges.edges().parents::<E>().map(|node| node.cs_id))
                        .collect();

                    let parent_edges = graph
                        .storage
                        .fetch_many_edges(&ctx, &parents, Prefetch::None)
                        .await?;

                    for (cs_id, edges) in parent_edges {
                        let base = edges.merge_ancestor_or_root::<E>().unwrap_or(edges.node());
                        heads_segment_frontier
                            .segments
                            .entry(base.generation::<E>())
                            .or_default()
                            .entry(base.cs_id)
                            .or_default()
                            .insert(cs_id);
                    }
                }
                anyhow::Ok(())
            }
        });

        let mut all_segments = Vec::new();
        let mut parent_locations = HashMap::new();
        while let Some(segment_handle) = rx.recv().await {
            let (mut segments, locations) = segment_handle.await??;
            all_segments.append(&mut segments);
            parent_locations.extend(locations);
        }

        // Fix up parents whose locations were determined later on.
        if !parent_locations.is_empty() {
            for segment in all_segments.iter_mut() {
                for parent in segment.parents.iter_mut() {
                    if let Some(location) = parent_locations.get(&parent.cs_id) {
                        parent.location = Some(location.clone());
                    }
                }
            }
        }

        // Await the segment generation handle to return any errors
        // encountered there to the user.
        segment_generation_handle.await??;

        Ok(all_segments)
    }

    /// Sort segments returned by `ancestors_difference_segments` in dfs order.
    pub fn dfs_order_segments(
        _ctx: &CoreContext,
        segments: Vec<ChangesetSegment>,
    ) -> Vec<ChangesetSegment> {
        let mut segment_children: BTreeMap<ChangesetId, Vec<(u64, ChangesetId)>> =
            Default::default();
        let mut segment_parents_count: BTreeMap<ChangesetId, usize> = Default::default();
        let mut stack = vec![];

        for segment in segments.iter() {
            for parent in segment.parents.iter() {
                // Segment parent has a location only if it belongs to another segment.
                if let Some(location) = parent.location {
                    *segment_parents_count.entry(segment.head).or_default() += 1;
                    segment_children
                        .entry(location.head)
                        .or_default()
                        .push((segment.length, segment.head));
                }
            }

            // All segment parents don't belong to any of the other segments.
            if *segment_parents_count.get(&segment.head).unwrap_or(&0) == 0 {
                stack.push(segment.head);
            }
        }
        // Sort to guarantee determinism.
        stack.sort();

        let mut segments = segments
            .into_iter()
            .map(|segment| (segment.head, segment))
            .collect::<HashMap<_, _>>();

        let mut sorted_segments = vec![];
        while let Some(segment_head) = stack.pop() {
            if let Some(children) = segment_children.remove(&segment_head) {
                // Iterate over children segments in reverse order of their length,
                // so that shortest segments end up on top of the stack.
                for (_length, child) in sorted(children).rev() {
                    let count = segment_parents_count.entry(child).or_default();
                    *count -= 1;
                    if *count == 0 {
                        stack.push(child);
                    }
                }
            }
            if let Some(segment) = segments.remove(&segment_head) {
                sorted_segments.push(segment);
            } else {
                panic!("Segment head {segment_head} not found in segments {segments:?}");
            }
        }
        sorted_segments
    }

    /// Returns all changesets in a segment in reverse topological order, verifying
    /// that there are no merge changesets in the segment except potentially base,
    /// and that base is an ancestor of head.
    async fn segment_changesets(
        &self,
        ctx: &CoreContext,
        head: ChangesetId,
        base: ChangesetId,
    ) -> Result<Vec<ChangesetId>> {
        let mut segment_cs_ids = vec![];
        let mut current_cs_id = head;

        loop {
            segment_cs_ids.push(current_cs_id);

            if current_cs_id == base {
                break;
            }

            let mut parents = self
                .changeset_parents(ctx, current_cs_id)
                .await?
                .into_iter();

            match (parents.next(), parents.next()) {
                (_, Some(_)) => {
                    return Err(anyhow!(
                        "Found merge changeset {current_cs_id} before segment base"
                    ));
                }
                (None, _) => {
                    return Err(anyhow!(
                        "Segment base {base} is not reachable from head {head}"
                    ));
                }
                (Some(parent), None) => current_cs_id = parent,
            }
        }

        Ok(segment_cs_ids)
    }

    /// Same as ancestors_difference_segments, but also verifies that:
    /// - The union of all segments matches exactly the returned changesets from ancestors_difference
    /// - All segments are disjoints, no two segments contain the same changeset.
    /// - The parents of each segment are correct.
    /// - No segment contains a merge changeset except potentially at its base.
    /// - Segments are returned in reverse topological order, each parent of each segment either
    ///   belong to a subsequent segment or is an ancestor of common.
    pub async fn verified_ancestors_difference_segments(
        &self,
        ctx: &CoreContext,
        heads: Vec<ChangesetId>,
        common: Vec<ChangesetId>,
    ) -> Result<Vec<ChangesetSegment>> {
        let (
            (ancestors_difference_stats, difference_cs_ids),
            (ancestors_difference_segments_stats, difference_segments),
        ) = futures::try_join!(
            self.ancestors_difference(ctx, heads.clone(), common.clone())
                .try_timed(),
            self.ancestors_difference_segments(ctx, heads.clone(), common.clone())
                .try_timed(),
        )?;

        debug!(
            "ancestors_difference stats {:?}, ancestors_difference_segments stats {:?}",
            ancestors_difference_stats, ancestors_difference_segments_stats
        );

        let difference_cs_ids: HashSet<_> = difference_cs_ids.into_iter().collect();

        let mut union_segments_cs_ids: HashMap<_, _> = Default::default();
        let mut segment_heads: HashSet<_> = Default::default();

        for (segment_num, segment) in difference_segments.iter().rev().enumerate() {
            let parents = self.changeset_parents(ctx, segment.base).await?;
            let segment_parents: SmallVec<ChangesetId, 1> =
                segment.parents.iter().map(|parent| parent.cs_id).collect();

            if segment_parents.as_slice() != parents.as_slice() {
                return Err(anyhow!(
                    "Incorrect segment parents, expected {:?} found {:?} for segment base {}",
                    segment_parents,
                    parents,
                    segment.base
                ));
            }

            for parent in segment.parents.iter() {
                if difference_cs_ids.contains(&parent.cs_id)
                    && !union_segments_cs_ids.contains_key(&parent.cs_id)
                {
                    return Err(anyhow!(
                        "Segments are not in reverse topological order, segment parent {parent} not found in any subsequent segment and isn't an ancestor of common",
                    ));
                }

                match (
                    parent.location,
                    union_segments_cs_ids.contains_key(&parent.cs_id),
                ) {
                    // If a location is provided, verify that it resolves to the correct changeset id.
                    // Also verify that location.head is a head of a subsequent segment.
                    (Some(location), _) => {
                        if !segment_heads.contains(&location.head) {
                            return Err(anyhow!(
                                "Segment parent location {location} isn't relative to a subsequent segment head"
                            ));
                        }

                        let location_head_depth = self
                            .storage
                            .fetch_edges(ctx, location.head)
                            .await?
                            .node()
                            .skip_tree_depth::<E>();
                        let location_level = match location_head_depth.cmp(&location.distance) {
                            Ordering::Less => {
                                return Err(anyhow!(
                                    "Invalid location {location}, location head depth is less than location distance",
                                ));
                            }
                            Ordering::Greater | Ordering::Equal => {
                                location_head_depth - location.distance
                            }
                        };
                        let resolved_location = self
                            .skip_tree_level_ancestor(ctx, location.head, location_level)
                            .await?
                            .ok_or_else(|| anyhow!("While resolving location {location}"))?;

                        if resolved_location.cs_id != parent.cs_id {
                            return Err(anyhow!(
                                "Incorrect location for parent of {}, location {} resolves to {}, expected {}",
                                segment.base,
                                location,
                                resolved_location.cs_id,
                                parent.cs_id,
                            ));
                        }
                    }
                    // If the parent belongs to another segment, a location must be provided.
                    (None, true) => {
                        return Err(anyhow!(
                            "Segment parent {} location is None, but it's contained in a subsequent segment",
                            parent.cs_id,
                        ));
                    }
                    _ => {}
                }
            }

            segment_heads.insert(segment.head);

            let segment_cs_ids = self
                .segment_changesets(ctx, segment.head, segment.base)
                .await?;

            for cs_id in segment_cs_ids {
                if !difference_cs_ids.contains(&cs_id) {
                    return Err(anyhow!(
                        "Changeset {cs_id} in segment {segment:?} doesn't belong to ancestors difference",
                    ));
                }
                if let Some(other_segment) = union_segments_cs_ids.insert(cs_id, segment) {
                    return Err(anyhow!(
                        "Changeset {cs_id} found in two segments: {segment:?}, {other_segment:?}",
                    ));
                }
            }

            if (segment_num + 1) % 1000 == 0 {
                debug!("finished verifying {} segments", segment_num + 1);
            }
        }

        debug!("finished verifying all segments");

        if let Some(cs_id) = difference_cs_ids
            .difference(&union_segments_cs_ids.into_keys().collect::<HashSet<_>>())
            .next()
        {
            return Err(anyhow!(
                "Changeset {cs_id} found in ancestors difference but is not contained in any segment",
            ));
        }

        Ok(difference_segments)
    }

    /// Returns a vec of length `count` of segment ancestors of `cs_id` (i.e. ancestors
    /// where the are no merge changesets between them and `cs_id`), that are `distance`
    /// generations lower than `cs_id`. The returned ancestors are ordered from highest
    /// generation to the lowest.
    ///
    /// Returns an error if any of the ancestors except possibly the last one is a
    /// merge changeset.
    ///
    /// Note: If `count` is zero, this function returns a single ancestor. This is done
    /// to match the behaviour of the segmented changelog implementation.
    pub async fn locations_to_changeset_ids(
        &self,
        ctx: &CoreContext,
        cs_id: ChangesetId,
        distance: u64,
        count: u64,
    ) -> Result<Vec<ChangesetId>> {
        let edges = self.storage.fetch_edges(ctx, cs_id).await?;
        let merge_or_root_ancestor = edges.merge_ancestor_or_root::<E>().unwrap_or(edges.node());

        // Check that the generation of the lowest requested ancestor is greater than or equal
        // to the generation of the nearest merge/root ancestor. Otherwise the request ancestor
        // doesn't belong to the same segment so we return an error.
        if edges
            .node()
            .generation::<E>()
            .value()
            .saturating_sub(distance)
            .saturating_sub(count.saturating_sub(1))
            < merge_or_root_ancestor.generation::<E>().value()
        {
            return Err(anyhow!(
                "Requested {}th segment ancestor of {}, found only {} segment ancestors",
                distance + count,
                cs_id,
                edges.node().generation::<E>().value()
                    - merge_or_root_ancestor.generation::<E>().value()
                    + 1,
            ));
        }

        // Find the ancestor that's at `distance` from `cs_id`.
        let mut ancestor = self
            .skip_tree_level_ancestor(ctx, cs_id, edges.node().skip_tree_depth::<E>() - distance)
            .await?
            .ok_or_else(|| {
                anyhow!(
                    "Failed to find skip tree level ancestor for {} at depth {}",
                    cs_id,
                    edges.node().skip_tree_depth::<E>() - distance
                )
            })?
            .cs_id;

        // We add the ancestor even if `count` is zero. This is the done to keep
        // the same behaviour as the segmented changelog implementation.
        let mut ancestors = vec![ancestor];

        // Traverse the parents of the ancestor `count` - 1 times to get the rest
        // of the ancestors.
        for index in 1..count {
            let ancestor_edges = self
                .storage
                .fetch_many_edges(ctx, &[ancestor], Prefetch::Hint(PrefetchTarget::LinearAncestors {
                    generation: FIRST_GENERATION,
                    steps: count - index,
                }))
                .await?
                .remove(&ancestor)
                .ok_or_else(|| anyhow!("Missing changeset from commit graph storage: {cs_id} (locations_to_changeset_ids)"))?
                .into_edges();

            ancestor = ancestor_edges
                .parents::<E>()
                .exactly_one()
                .map_err(|parents| {
                    anyhow!(
                        "Expected exactly one parent for segment ancestor {}, found {}",
                        ancestor,
                        parents.len()
                    )
                })?
                .cs_id;
            ancestors.push(ancestor);
        }

        Ok(ancestors)
    }

    /// Same as changeset_ids_to_locations but all changesets in `heads` and `targets` must
    /// all have the same base (i.e. nearest merge/root ancestor).
    async fn changeset_ids_to_locations_same_base(
        &self,
        ctx: &CoreContext,
        heads: Vec<ChangesetId>,
        targets: Vec<ChangesetId>,
    ) -> Result<HashMap<ChangesetId, Location>> {
        let (targets_edges, heads_edges) = futures::try_join!(
            self.storage.fetch_many_edges(ctx, &targets, Prefetch::None),
            self.storage.fetch_many_edges(ctx, &heads, Prefetch::None),
        )?;

        // Group `targets` by their generations.
        let mut targets_frontier: BTreeMap<Generation, HashSet<ChangesetId>> = Default::default();
        for (target, edges) in targets_edges {
            targets_frontier
                .entry(edges.node().generation::<E>())
                .or_default()
                .insert(target);
        }

        // Group `heads` by their generations. This frontier will be lowered
        // so we need to additionally store for each changeset where it
        // originated from (its initial id and generation).
        let mut heads_frontier: BTreeMap<
            Generation,
            HashMap<ChangesetId, (ChangesetId, Generation)>,
        > = Default::default();
        for (head, edges) in heads_edges {
            heads_frontier
                .entry(edges.node().generation::<E>())
                .or_default()
                .insert(head, (head, edges.node().generation::<E>()));
        }

        let mut mapping: HashMap<ChangesetId, Location> = Default::default();

        while let Some((targets_generation, targets)) = targets_frontier.pop_last() {
            // Lower all changesets in the heads frontier that have a generation
            // higher than `targets_generation` down to `targets_generation`.
            loop {
                match heads_frontier.last_key_value() {
                    Some((heads_generation, _)) if *heads_generation > targets_generation => {}
                    _ => break,
                }

                if let Some((_, heads)) = heads_frontier.pop_last() {
                    let heads_edges = self
                        .storage
                        .fetch_many_edges(
                            ctx,
                            &heads.keys().copied().collect::<Vec<_>>(),
                            Prefetch::for_exact_skip_tree_traversal(targets_generation),
                        )
                        .await?;

                    // Lower each head to either it's skew binary ancestor if it's
                    // generation is not less than `targets_generation` or to its
                    // immediate parent otherwise.
                    for (head, origin) in heads {
                        let edges = heads_edges.get(&head).ok_or_else(|| {
                            anyhow!("Missing changeset edges in commit graph {head}")
                        })?;

                        if let Some(ancestor) = edges
                            .lowest_skip_tree_edge_with::<E, _, _>(|ancestor| {
                                futures::future::ok(
                                    ancestor.generation::<E>() >= targets_generation,
                                )
                            })
                            .await?
                        {
                            heads_frontier
                                .entry(ancestor.generation::<E>())
                                .or_default()
                                .insert(ancestor.cs_id, origin);
                        }
                    }
                }
            }

            for target in targets {
                // Check if this target changeset is contained in the lowered
                // heads frontier, and add a location relative to the origin
                // of the head if so.
                if let Some(frontier) = heads_frontier.get(&targets_generation) {
                    if let Some((origin_head, origin_head_generation)) = frontier.get(&target) {
                        mapping.insert(
                            target,
                            Location {
                                cs_id: *origin_head,
                                distance: origin_head_generation.value()
                                    - targets_generation.value(),
                            },
                        );
                    }
                }
            }
        }

        Ok(mapping)
    }

    /// Returns a map of locations for all changesets in `targets` that are ancestors of
    /// any changeset in `heads`, ignoring other changesets. Each location is of the form
    /// `cs_id~distance` which points to the `distance`-th ancestor of `cs_id`. The `cs_id`
    /// in each location must be either a changeset in `heads` or a parent of a merge ancestor
    /// of a changeset in `heads`.
    pub async fn changeset_ids_to_locations(
        &self,
        ctx: &CoreContext,
        heads: Vec<ChangesetId>,
        targets: Vec<ChangesetId>,
    ) -> Result<HashMap<ChangesetId, Location>> {
        let (targets_frontier, mut heads_frontier) = futures::try_join!(
            self.segment_frontier(ctx, targets),
            self.segment_frontier(ctx, heads),
        )?;

        let mut same_base_futures = vec![];

        // Iterate over changesets in targets grouped by the generation of their base
        // (nearest merge/root ancestor) from the highest generation to the lowest.
        for (generation, targets_segments) in targets_frontier.segments.into_iter().rev() {
            // Lower the heads frontier so that the highest generation of the base
            // of each changeset is less than or equal to the targets base generation.
            self.lower_segment_frontier(ctx, &mut heads_frontier, generation)
                .await?;

            // Iterate over changesets in targets grouped by their base.
            for (base, targets) in targets_segments {
                if let Some(heads) = heads_frontier
                    .segments
                    .get(&generation)
                    .and_then(|segments| segments.get(&base))
                {
                    // Calculate locations for targets and heads that share the same base.
                    same_base_futures.push(self.changeset_ids_to_locations_same_base(
                        ctx,
                        heads.iter().copied().collect(),
                        targets.into_iter().collect(),
                    ));
                }
            }
        }

        stream::iter(same_base_futures)
            .buffer_unordered(100)
            .map_ok(|mapping| stream::iter(mapping).map(Ok))
            .try_flatten()
            .try_collect()
            .await
    }
}
