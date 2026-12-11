/-
Copyright (c) Meta Platforms, Inc. and affiliates.

This software may be used and distributed according to the terms of the
GNU General Public License version 2.
-/

import PrefixTree.ExpandSpec
import PrefixTree.Prelude

namespace Mononoke.ExpansionSpec

open Aeneas Aeneas.Std Result
open Mononoke.PrefixTreeProof
open AllocModels
open CoreModels
open SmallvecModels
open Aeneas.Std.alloc.vec
open Aeneas.Data.ListN

def view (node : Tree V) : NodeView V (Tree V) :=
  ⟨node.«prefix».val, node.value, node.edges.entries⟩

private theorem collect_edges (entries acc : List (Edge V)) :
    alloc.vec.FromIteratorVec.iterToList (childMapIter V) { remaining := entries } acc =
      .ok (acc.reverse ++ entries) := by
  induction entries generalizing acc with
  | nil =>
    rw [alloc.vec.FromIteratorVec.iterToList.eq_def, List.append_nil]
    simp [childMapIter, ChildMapIter.CoreIterTraitsIteratorIteratorPair,
      MapIter.next]
  | cons edge edges ih =>
    rw [alloc.vec.FromIteratorVec.iterToList.eq_def]
    simp [childMapIter, ChildMapIter.CoreIterTraitsIteratorIteratorPair,
      MapIter.next, ih]

/-- The landed Vec implementation has the same contract when its output fits in `usize`. -/
theorem baseline_expand_correct (node : Tree V) (hbound : node.edges.entries.length ≤ Usize.max) :
    (do
      let (root, children) ← node.expand
      ok (root, children.val.map (fun edge : Edge V => (edge.1, view edge.2)))) =
      .ok (expandSpec view (view node)) := by
  cases node with
  | mk stem value edges =>
    obtain ⟨_, bytes, bound⟩ := stem
    cases bytes with
    | nil =>
      change edges.entries.length ≤ Usize.max at hbound
      cases value <;>
        simp [view, expandSpec, TreeOps.expand,
          SmallVec.deref,
          RustSlice.split_first, CoreModels.Slice.splitFirst, Slice.val,
          TreeOps.prefix, ListN.toList,
          RustOption.map, ExpandValue.call_once,
          MapIter.into_iter,
          core.iter.traits.iterator.Iterator.collect.default, alloc.vec.FromIteratorVec.from_iter,
          core.iter.traits.collect.IntoIterator.Blanket.into_iter, collect_edges, hbound]
    | cons byte tail =>
      simp [view, expandSpec, TreeOps.expand,
        SmallVec.deref,
        RustSlice.split_first, CoreModels.Slice.splitFirst,
        Slice.Insts.SmallvecToSmallVec.to_smallvec,
        TreeOps.prefix, Slice.val, ListN.toList,
        lift, alloc.slice.Slice.into_vec, Vec.val, Array.to_slice, Array.make,
        Array.from, Array.val, Slice.from, ListN.fromList,
        TreeOps.value, TreeOps.edges]
      suffices ∀ (xs : List U8),
          (ListN.fromList xs).toList = xs from this tail.toList
      intro xs
      induction xs <;> simp_all [ListN.toList, ListN.fromList]

open Lean Elab Command in
run_cmd do
  let axioms ← liftCoreM (collectAxioms ``baseline_expand_correct)
  for axiomName in axioms do
    unless [``propext, ``Classical.choice, ``Quot.sound].contains axiomName do
      throwError "unexpected axiom: {axiomName}"

#print axioms baseline_expand_correct

end Mononoke.ExpansionSpec
