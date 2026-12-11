/-
Copyright (c) Meta Platforms, Inc. and affiliates.

This software may be used and distributed according to the terms of the
GNU General Public License version 2.
-/

import TrieMap.Spec
import TrieMap.Prelude

namespace Mononoke.TrieMapSpec

open Aeneas Aeneas.Std Result
open AllocModels CoreModels
open Aeneas.Std.alloc.vec

private theorem collect_edges (entries acc : List (Edge V)) :
    FromIteratorVec.iterToList (edgeIter V) { remaining := entries } acc =
      .ok (acc.reverse ++ entries) := by
  induction entries generalizing acc with
  | nil =>
    rw [FromIteratorVec.iterToList.eq_def, List.append_nil]
    simp [edgeIter,
      EdgeIter.CoreIterTraitsIteratorIteratorPair,
      MapIter.next]
  | cons edge edges ih =>
    rw [FromIteratorVec.iterToList.eq_def]
    simp [edgeIter,
      EdgeIter.CoreIterTraitsIteratorIteratorPair,
      MapIter.next, ih]

/-- Only the `Vec` length proof is erased; children are compared at their full translated type. -/
theorem expand_correct (node : Trie V) (horder : OrderedEdges node.edges.entries) :
    (do
      let (root, children) ← node.expand
      ok (root, children.val)) = .ok (expandSpec node.value node.edges.entries) := by
  have hbound := (orderedEdges_length_le _ horder).trans (show 256 ≤ Usize.max by scalar_tac)
  cases hvalue : node.value <;>
    simp [TrieOps.expand, expandSpec, hvalue, RustOption.map,
      ExpandValue.call_once,
      MapIter.into_iter,
      core.iter.traits.iterator.Iterator.collect.default, FromIteratorVec.from_iter,
      core.iter.traits.collect.IntoIterator.Blanket.into_iter, collect_edges, hbound]

open Lean Elab Command in
run_cmd do
  let axioms ← liftCoreM (collectAxioms ``expand_correct)
  for axiomName in axioms do
    unless [``propext, ``Classical.choice, ``Quot.sound].contains axiomName do
      throwError "unexpected axiom in expand_correct: {axiomName}"

#print axioms expand_correct

end Mononoke.TrieMapSpec
