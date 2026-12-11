/-
Copyright (c) Meta Platforms, Inc. and affiliates.

This software may be used and distributed according to the terms of the
GNU General Public License version 2.
-/
import PrefixTree.Prelude
import PrefixTree.Represents

namespace Mononoke.PrefixTree

open Aeneas Aeneas.Std Result
open Mononoke.PrefixTreeProof
open mononoke_types
open Mononoke.PrefixTreeMutation (Lookup absent)
open Mononoke.PrefixTreeMutation.Pinned (WellFormed)

private def execute (d : core.default.Default V) (tree : Tree V) : List (Edit V) → Result (Tree V)
  | [] => ok tree
  | edit :: rest => do
    let after ← edit.run d tree
    execute d after rest

private theorem execute_represents (d : core.default.Default V) (default : V) (hd : d.default = ok default)
    (edits : List (Edit V)) {tree : Tree V} {S : Lookup U8 V} (h : Represents tree S) (wf : WellFormed tree) :
    ∃ after, execute d tree edits = ok after ∧ Represents after (edits.foldl (Edit.onMap default) S) ∧
      WellFormed after := by
  induction edits generalizing tree S with
  | nil => exact ⟨tree, rfl, h, wf⟩
  | cons edit rest ih =>
    obtain ⟨next, hNext, hRep, hwf⟩ := edit.run_represents d default hd h
    obtain ⟨after, hAfter, hFinal, hAfterWf⟩ := ih hRep (hwf wf)
    exact ⟨after, by simp only [execute, hNext, bind_ok, hAfter], hFinal, hAfterWf⟩

/-- The map observation holds after every history prefix, not just immediately after a write. -/
theorem prefix_tree_refines_map (d : core.default.Default V) (default : V)
    (hd : d.default = ok default) (edits : List (Edit V)) (query : Slice U8) :
    (do
      let empty ← (treeDefault V).default
      let tree ← execute d empty edits
      tree.get sliceAsRef query) =
      ok ((edits.foldl (Edit.onMap default) absent) query.val) := by
  obtain ⟨empty, hDefault, hEmpty, hEmptyWf⟩ := default_represents V
  obtain ⟨after, hExec, hRep, _⟩ := execute_represents d default hd edits hEmpty hEmptyWf
  rw [hDefault, bind_ok, hExec, bind_ok]
  exact get_represents sliceAsRef hRep query query rfl

/-- Only states reached from `Default` through the map operations are covered:
    callers can also construct `PrefixTree` values by assigning its public fields. -/
theorem is_empty_after_edits (d : core.default.Default V) (default : V)
    (hd : d.default = ok default) (edits : List (Edit V)) :
    ∃ b, (do
      let empty ← (treeDefault V).default
      let tree ← execute d empty edits
      tree.is_empty) = ok b ∧
      (b = true ↔ ∀ q, (edits.foldl (Edit.onMap default) absent) q = none) := by
  obtain ⟨empty, hDefault, hEmpty, hEmptyWf⟩ := default_represents V
  obtain ⟨after, hExec, hRep, hWf⟩ := execute_represents d default hd edits hEmpty hEmptyWf
  obtain ⟨b, hResult, hEmptyIff⟩ := is_empty_represents hWf hRep
  exact ⟨b, by rw [hDefault, bind_ok, hExec, bind_ok, hResult], hEmptyIff⟩

open Lean Elab Command in
run_cmd do
  for decl in [``prefix_tree_refines_map, ``is_empty_after_edits] do
    for axiomName in ← liftCoreM (collectAxioms decl) do
      unless [``propext, ``Classical.choice, ``Quot.sound].contains axiomName do
        throwError "unexpected axiom in {decl}: {axiomName}"

end Mononoke.PrefixTree
