/-
Copyright (c) Meta Platforms, Inc. and affiliates.

This software may be used and distributed according to the terms of the
GNU General Public License version 2.
-/
import PrefixTree.Prelude
import PrefixTree.PrefixCount

namespace Mononoke.PrefixTreeMutation.Pinned
open Aeneas Aeneas.Std Result
open Mononoke.PrefixTreeProof
open CoreModels
open Mononoke.PrefixTreeProof.CommonPrefix
open mononoke_types

private theorem count_empty_left (a b : Slice U8) (j : Nat) (n : Usize)
    (h : a.val.drop j = []) : count ⟨⟨⟨a, j⟩, ⟨b, j⟩⟩, false, ()⟩ n = ok n := by
  have hb := List.drop_eq_nil_iff.mp h
  unfold count
  rw [core.iter.traits.iterator.Iterator.count.default.count.eq_def]
  simp [takeIter, pairIter, iter,
    TakeWhileInst.next,
    ZipInst.next,
    SliceIter.next, Nat.not_lt.mpr hb]

private theorem count_empty_right (a b : Slice U8) (j : Nat) (n : Usize)
    (h : b.val.drop j = []) : count ⟨⟨⟨a, j⟩, ⟨b, j⟩⟩, false, ()⟩ n = ok n := by
  have hb := List.drop_eq_nil_iff.mp h
  unfold count
  rw [core.iter.traits.iterator.Iterator.count.default.count.eq_def]
  by_cases ha : j < a.val.length <;> simp [takeIter, pairIter, iter,
    TakeWhileInst.next,
    ZipInst.next,
    SliceIter.next, ha, Nat.not_lt.mpr hb]

private theorem step_index (a : Slice U8) (j : Nat) (x : U8) (tail : List U8)
    (h : a.val.drop j = x :: tail) :
    SliceIter.next ⟨a, j⟩ = ok (some x, ⟨a, j+1⟩) := by
  have hj : j < a.val.length := by
    have he := congrArg List.length h
    simp at he
    omega
  have hx : a.val[j]? = some x := by
    have he := congrArg (fun xs : List U8 => xs[0]?) h
    simpa [List.getElem?_drop] using he
  simp [SliceIter.next, hj]
  change a.val[j]'hj = x
  exact (List.getElem?_eq_some_iff.mp hx).2

private theorem prefixCount_cons (x y : U8) (xs ys : List U8) :
    prefixCount (x :: xs) (y :: ys) = if x = y then prefixCount xs ys + 1 else 0 := by
  by_cases h : x = y <;> simp [prefixCount, h]

private theorem count_cons (a b : Slice U8) (j : Nat) (n : Usize)
    (x y : U8) (xs ys : List U8) (ha : a.val.drop j = x :: xs) (hb : b.val.drop j = y :: ys) :
    count ⟨⟨⟨a, j⟩, ⟨b, j⟩⟩, false, ()⟩ n =
      if x = y then count ⟨⟨⟨a, j+1⟩, ⟨b, j+1⟩⟩, false, ()⟩ (n.wrapping_add 1#usize)
      else ok n := by
  conv_lhs => unfold count; rw [core.iter.traits.iterator.Iterator.count.default.count.eq_def]
  by_cases h : x = y <;> simp [takeIter, pairIter, iter, pred,
    TakeWhileInst.next,
    ZipInst.next,
    step_index a j x xs ha, step_index b j y ys hb,
    Predicate.call_mut,
    core.cmp.impls.PartialEqU8.eq, lift, h, count]

theorem wrap_succ (i : Usize) (h : i.val < Usize.max) :
    (i.wrapping_add 1#usize).val = i.val + 1 := by
  unfold Usize.wrapping_add UScalar.wrapping_add
  change (UScalar.bv i + UScalar.bv (1#usize : Usize)).toNat = i.val + 1
  rw [BitVec.toNat_add, UScalar.bv_toNat, UScalar.bv_toNat]
  have h1 : (1#usize : Usize).val = 1 := by simp
  rw [h1, UScalarTy.Usize_numBits_eq, ← Usize.max_succ_eq_pow, Nat.mod_eq_of_lt]
  omega

private theorem count_val (a b : Slice U8) (j : Nat) (n : Usize)
    (hn : n.val + (a.val.drop j).length ≤ Usize.max) :
    ∃ i, count ⟨⟨⟨a, j⟩, ⟨b, j⟩⟩, false, ()⟩ n = ok i ∧
      i.val = n.val + prefixCount (a.val.drop j) (b.val.drop j) := by
  cases ha : a.val.drop j with
  | nil => exact ⟨n, count_empty_left a b j n ha, by simp [prefixCount]⟩
  | cons x xs =>
    cases hb : b.val.drop j with
    | nil => exact ⟨n, count_empty_right a b j n hb, by simp [prefixCount]⟩
    | cons y ys =>
      rw [count_cons a b j n x y xs ys ha hb, prefixCount_cons]
      by_cases h : x = y
      · simp only [h, ite_true]
        have ha' : a.val.drop (j+1) = xs := by rw [← List.drop_drop]; rw [ha]; rfl
        have hb' : b.val.drop (j+1) = ys := by rw [← List.drop_drop]; rw [hb]; rfl
        have hnext : (n.wrapping_add 1#usize).val = n.val + 1 := by
          apply wrap_succ
          rw [ha] at hn
          simp at hn
          omega
        have hsmall : (a.val.drop (j+1)).length < (a.val.drop j).length := by simp [ha, ha']
        obtain ⟨i, hi, hval⟩ := count_val a b (j+1) (n.wrapping_add 1#usize) (by
          rw [ha']
          rw [ha] at hn
          simp at hn
          omega)
        exact ⟨i, hi, by rw [hval, ha', hb', hnext]; omega⟩
      · exact ⟨n, by simp [h], by simp [h]⟩
termination_by (a.val.drop j).length
decreasing_by exact hsmall

theorem common_prefix_exact (a b : Slice U8) :
    ∃ common, prefix_tree.common_prefix a b = ok common ∧
      common.val = a.val.take (prefixCount a.val b.val) := by
  obtain ⟨i, hi, hival⟩ := count_val a b 0 0#usize (by simp)
  have hval : i.val = prefixCount a.val b.val := by simpa using hival
  unfold prefix_tree.common_prefix
  have hcount : core.iter.traits.iterator.Iterator.count.default takeIter
      (⟨⟨⟨a, 0⟩, ⟨b, 0⟩⟩, false, ()⟩ : TW) = ok i := hi
  simp [RustSlice.iter, core.iter.traits.iterator.Iterator.zip.trait_default,
    core.iter.traits.iterator.Iterator.zip.default, core.iter.traits.collect.IntoIterator.Blanket.into_iter,
    core.iter.traits.iterator.Iterator.take_while.trait_default,
    core.iter.traits.iterator.Iterator.take_while.default, hcount]
  simp [core.slice.index.SliceIndexRangeToUsizeSlice.index, Slice.length, List.slice,
    hval, (prefixCount_bounds a.val b.val).1]

end Mononoke.PrefixTreeMutation.Pinned
