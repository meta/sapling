/-
Copyright (c) Meta Platforms, Inc. and affiliates.

This software may be used and distributed according to the terms of the
GNU General Public License version 2.
-/

import AllocModels.BTreeMap
import CoreModels.Cmp

namespace Mononoke.TrieMapSpec

open Aeneas.Std (U8)

/-- The specification treats child subtrees as opaque values. -/
def expandSpec (root : Option V) (entries : List (U8 × Child)) :
    Option V × List (U8 × Child) :=
  (root, entries)

/-- A trie map has at most one edge per byte, in unsigned byte order. -/
def OrderedEdges (entries : List (U8 × Child)) : Prop :=
  entries.Pairwise (fun a b => a.1.val < b.1.val)

private theorem length_le_sup (entries : List (U8 × Child)) (lo : Nat)
    (hlo : lo ≤ 256) (horder : OrderedEdges entries)
    (hrange : ∀ edge ∈ entries, lo ≤ edge.1.val) :
    lo + entries.length ≤ 256 := by
  induction entries generalizing lo with
  | nil => simpa using hlo
  | cons e rest ih =>
    obtain ⟨hlt, hrest⟩ := List.pairwise_cons.mp horder
    have he := hrange e (by simp)
    have hbyte : e.1.val < 256 := e.1.bv.isLt
    have hh := ih (e.1.val + 1) hbyte hrest (fun edge hedge => hlt edge hedge)
    simp only [List.length_cons]
    omega

theorem orderedEdges_length_le (entries : List (U8 × Child))
    (horder : OrderedEdges entries) : entries.length ≤ 256 := by
  simpa using length_le_sup entries 0 (Nat.zero_le 256) horder (fun _ _ => Nat.zero_le _)

open scoped CoreModels in
/-- A missing edge is distinct from a present edge whose subtree has no root value or children.
    The child at a byte is the one the map's ordered search finds. -/
def extractPrefixSpec (entries : Child → List (U8 × Child)) :
    List U8 → Child → Option Child
  | [], node => some node
  | byte :: tail, node =>
    AllocModels.OrderedEntries.search byte (entries node) >>= extractPrefixSpec entries tail

end Mononoke.TrieMapSpec
