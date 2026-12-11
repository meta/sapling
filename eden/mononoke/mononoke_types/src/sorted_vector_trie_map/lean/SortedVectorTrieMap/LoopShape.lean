/-
Copyright (c) Meta Platforms, Inc. and affiliates.

This software may be used and distributed according to the terms of the
GNU General Public License version 2.
-/

import SortedVectorTrieMap.Range

namespace SortedVectorProof

/-- Source-shaped loop with the final flush threaded into its postcondition. -/
def finishSpans (stop : Nat) (pending : Option (Byte × Nat)) : List Span :=
  pending.toList.map fun (byte, start) => ⟨byte, start, stop⟩

def loopSpans (stop index : Nat) (pending : Option (Byte × Nat)) : List Byte → List Span
  | [] => finishSpans stop pending
  | byte :: rest =>
    match pending with
    | none => loopSpans stop (index + 1) (some (byte, index)) rest
    | some (previous, start) =>
      if byte = previous then loopSpans stop (index + 1) pending rest
      else ⟨previous, start, index⟩ :: loopSpans stop (index + 1) (some (byte, index)) rest

theorem loopSpans_scan (byte : Byte) (start index : Nat) (labels : List Byte) :
    loopSpans (index + labels.length) index (some (byte, start)) labels = scan byte start index labels := by
  induction labels generalizing byte start index with
  | nil => rfl
  | cons next rest ih =>
    rw [loopSpans, scan]
    have he : index + (next :: rest).length = (index + 1) + rest.length := by simp; omega
    rw [he]
    split <;> simp [*]

theorem loopSpans_start (start : Nat) (labels : List Byte) (hfast :
    ∀ byte rest, labels = byte :: rest → (rest.isEmpty || labels.getLast? == some byte) = false) :
    loopSpans (start + labels.length) start none labels = spans start labels := by
  cases labels with
  | nil => rfl
  | cons byte rest =>
    simp only [loopSpans, spans, hfast byte rest rfl, Bool.false_eq_true, ite_false]
    rw [show start + (byte :: rest).length = (start + 1) + rest.length by simp; omega]
    exact loopSpans_scan byte start (start + 1) rest

theorem key_ne_of_lex {a b : Key} (h : List.Lex (· < ·) a b) : a ≠ b := by
  intro he
  subst b
  induction a with
  | nil => cases h
  | cons byte rest ih =>
    cases h with
    | rel h => exact (lt_irrefl _ h)
    | cons h => exact ih h

theorem RangeView.entriesDistinct (view : RangeView V) {stem : Key} (hv : view.Valid stem) :
    (view.entries.map Prod.fst).Nodup := by
  have hs := relative_sorted hv.2
  rw [← hv.1] at hs
  exact List.nodup_iff_pairwise_ne.mpr (List.pairwise_map.mpr (hs.imp key_ne_of_lex))

end SortedVectorProof
