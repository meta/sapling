/-
Copyright (c) Meta Platforms, Inc. and affiliates.

This software may be used and distributed according to the terms of the
GNU General Public License version 2.
-/
import PrefixTree.MutationSpec

namespace Mononoke.PrefixTreeMutation

variable {Byte : Type} [DecidableEq Byte]

/-- Pure counterpart of `iter().zip().take_while(eq).count()`. This is not a
    replacement for the generated `common_prefix`; connect its result separately. -/
def prefixCount (stem key : Key Byte) : Nat :=
  ((stem.zip key).takeWhile (fun (a, b) => decide (a = b))).length

inductive Split (Byte : Type) where
  | same
  | keyPrefix (oldByte : Byte) (oldTail : Key Byte)
  | stemPrefix (newByte : Byte) (newTail : Key Byte)
  | diverge (oldByte newByte : Byte) (oldTail newTail : Key Byte)

/-- The four disjoint ways the suffixes after a maximal prefix may look. -/
def Split.Holds (common stem key : Key Byte) : Split Byte → Prop
  | .same => stem = common ∧ key = common
  | .keyPrefix b tail => stem = common ++ b :: tail ∧ key = common
  | .stemPrefix b tail => stem = common ∧ key = common ++ b :: tail
  | .diverge b c bs cs => stem = common ++ b :: bs ∧ key = common ++ c :: cs ∧ c ≠ b

theorem prefixCount_bounds (stem key : Key Byte) :
    prefixCount stem key ≤ stem.length ∧ prefixCount stem key ≤ key.length := by
  induction stem generalizing key with
  | nil => simp [prefixCount]
  | cons a as ih =>
    cases key with
    | nil => simp [prefixCount]
    | cons b bs =>
      by_cases h : a = b
      · subst b
        have he : prefixCount (a :: as) (a :: bs) = prefixCount as bs + 1 := by
          simp [prefixCount]
        obtain ⟨hs, hk⟩ := ih bs
        simp [he, hs, hk]
      · simp [prefixCount, h]

theorem prefixCount_cases (stem key : Key Byte) :
    ∃ split : Split Byte, split.Holds (stem.take (prefixCount stem key)) stem key := by
  induction stem generalizing key with
  | nil =>
    cases key with
    | nil => exact ⟨.same, by simp [Split.Holds]⟩
    | cons b bs => exact ⟨.stemPrefix b bs, by simp [Split.Holds]⟩
  | cons a as ih =>
    cases key with
    | nil => exact ⟨.keyPrefix a as, by simp [Split.Holds, prefixCount]⟩
    | cons b bs =>
      by_cases h : a = b
      · subst b
        have count : prefixCount (a :: as) (a :: bs) = prefixCount as bs + 1 := by
          simp [prefixCount]
        obtain ⟨split, hs⟩ := ih bs
        exact ⟨split, by cases split <;> simpa [Split.Holds, count] using hs⟩
      · exact ⟨.diverge a b as bs, by simp [Split.Holds, prefixCount, h, Ne.symm h]⟩

open Lean Elab Command in
run_cmd do
  for declaration in [``prefixCount_cases, ``prefixCount_bounds] do
    let axioms ← liftCoreM (collectAxioms declaration)
    for axiomName in axioms do
      unless [``propext, ``Classical.choice, ``Quot.sound].contains axiomName do
        throwError "unexpected axiom in {declaration}: {axiomName}"

end Mononoke.PrefixTreeMutation
