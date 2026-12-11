/-
Copyright (c) Meta Platforms, Inc. and affiliates.

This software may be used and distributed according to the terms of the
GNU General Public License version 2.
-/

import TrieMap.Prelude
import TrieMap.ExpandCorrect

namespace Mononoke.TrieMapSpec

open Aeneas Aeneas.Std Result ControlFlow AllocModels CoreModels
open _root_.alloc.collections.btree.map
open Aeneas.Std.core.slice.iter
open scoped CoreModels

private theorem next_of_has_byte (bytes : Slice U8) (i : Nat) (hi : i < bytes.val.length) :
    IteratorSliceIter.next (⟨bytes, i⟩ : Iter U8) =
      .ok (some bytes.val[i], ⟨bytes, i + 1⟩) := by
  have hit : i < (Slice.len bytes).val := by simpa using hi
  unfold IteratorSliceIter.next
  rw [dite_eq_left hit]
  rfl

private theorem extract_loop_correct (bytes : Slice U8) (remaining i : Nat)
    (hr : bytes.val.length - i = remaining) (node : Trie V) :
    TrieOps.extract_prefix_loop ⟨bytes, i⟩ node =
      .ok (extractPrefixSpec (fun n : Trie V => n.edges.entries) (bytes.val.drop i) node) := by
  let body := fun (it, n) => @ExtractLoop.body V it n
  change loop body (⟨bytes, i⟩, node) = _
  induction remaining generalizing i node with
  | zero =>
    have hlength : bytes.val.length ≤ i := by omega
    have hdrop : bytes.val.drop i = [] := List.drop_eq_nil_of_le hlength
    have hnext : IteratorSliceIter.next (⟨bytes, i⟩ : Iter U8) =
        .ok (none, ⟨bytes, i⟩) := by
      have hit : ¬ i < (Slice.len bytes).val := by simpa using Nat.not_lt.mpr hlength
      unfold IteratorSliceIter.next
      rw [dite_eq_right hit]
    have hstep : body (⟨bytes, i⟩, node) = .ok (.done (some node)) := by
      change ExtractLoop.body ⟨bytes, i⟩ node = _
      simp [ExtractLoop.body, hnext]
    rw [loop.eq_def, hstep, bind_ok, hdrop]
    rfl
  | succ remaining ih =>
    have hi : i < bytes.val.length := by omega
    have hnew : bytes.val.length - (i + 1) = remaining := by omega
    have hdrop : bytes.val.drop i = bytes.val[i] :: bytes.val.drop (i + 1) :=
      List.drop_eq_getElem_cons hi
    have hstep : body (⟨bytes, i⟩, node) =
        .ok (match OrderedEntries.search bytes.val[i] node.edges.entries with
          | none => .done none
          | some child => .cont (⟨bytes, i + 1⟩, child)) := by
      change ExtractLoop.body ⟨bytes, i⟩ node = _
      unfold ExtractLoop.body
      rw [next_of_has_byte bytes i hi]
      have hremove := BTreeMap.remove_erase
        allocatorClone (core.borrow.Borrow.Blanket U8)
        OrdU8 OrdU8 (fun _ => rfl) cmp_u8 node.edges bytes.val[i]
      cases hchild : OrderedEntries.search bytes.val[i] node.edges.entries <;>
        simp [hremove, hchild, RustOption.branch,
          RustOption.from_residual,
          core.intrinsics.assume, read_discriminant]
    rw [hdrop, extractPrefixSpec, loop.eq_def, hstep]
    cases OrderedEntries.search bytes.val[i] node.edges.entries with
    | none => simp
    | some child => simpa using ih (i + 1) hnew child

/-- An empty prefix returns the input trie even when it has no root value or children. -/
theorem extract_prefix_correct (node : Trie V) (bytes : Slice U8) :
    node.extract_prefix bytes =
      .ok (extractPrefixSpec (fun n : Trie V => n.edges.entries) bytes.val node) := by
  simpa [TrieOps.extract_prefix,
    SharedSlice.Insts.CoreIterTraitsCollectIntoIteratorSharedIter.into_iter] using
    extract_loop_correct bytes bytes.val.length 0 (Nat.sub_zero _) node

open Lean Elab Command in
run_cmd do
  let axioms ← liftCoreM (collectAxioms ``extract_prefix_correct)
  for axiomName in axioms do
    unless [``propext, ``Classical.choice, ``Quot.sound].contains axiomName do
      throwError "unexpected axiom in extract_prefix_correct: {axiomName}"

#print axioms extract_prefix_correct

end Mononoke.TrieMapSpec
