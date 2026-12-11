/-
Copyright (c) Meta Platforms, Inc. and affiliates.

This software may be used and distributed according to the terms of the
GNU General Public License version 2.
-/
import PrefixTree.MutationSpec

namespace Mononoke.PrefixTreeMutation

/-- A representation witness for access to one physical node. Traversal recurses on
    key length, so the theorem does not rely on an assumed insertion operation. -/
structure NodeView (Byte Tree V : Type) where
  stem : Tree → Key Byte
  value : Tree → Option V
  child : Tree → Byte → Option Tree

namespace NodeView
variable {Byte Tree V : Type} [DecidableEq Byte]

private theorem strip_consumes {p key : Key Byte} {b : Byte} {tail : Key Byte}
    (h : strip p key = some (b :: tail)) : tail.length < key.length := by
  have he := (strip_eq_some_iff p key _).mp h
  simp [he]
  omega

set_option linter.unusedVariables false in
def lookup (view : NodeView Byte Tree V) (tree : Tree) (key : Key Byte) : Option V :=
  match h : strip (view.stem tree) key with
  | none => none
  | some [] => view.value tree
  | some (b :: tail) =>
    match view.child tree b with
    | none => none
    | some child => lookup view child tail
termination_by key.length
decreasing_by exact strip_consumes h

def edgeObservations (view : NodeView Byte Tree V) (tree : Tree) : Edges Byte V :=
  fun b suffix => (view.child tree b).bind (fun child => view.lookup child suffix)

theorem lookup_as_node (view : NodeView Byte Tree V) (tree : Tree) :
    view.lookup tree = node (view.stem tree) (view.value tree) (view.edgeObservations tree) := by
  funext q
  rw [lookup.eq_def]
  unfold node
  cases strip (view.stem tree) q with
  | none => rfl
  | some rest =>
    cases rest with
    | nil => rfl
    | cons b tail => cases h : view.child tree b <;> simp [edgeObservations, h]

end NodeView
end Mononoke.PrefixTreeMutation
