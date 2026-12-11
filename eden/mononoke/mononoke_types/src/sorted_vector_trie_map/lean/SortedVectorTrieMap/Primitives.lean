/-
Copyright (c) Meta Platforms, Inc. and affiliates.

This software may be used and distributed according to the terms of the
GNU General Public License version 2.
-/

import SortedVectorTrieMap.LoopShape
import SortedVectorTrieMap.Prelude

namespace SortedVectorProof.Rust

open Aeneas Aeneas.Std Result ControlFlow
open Aeneas.Std.alloc.vec
open Aeneas.Std.core.clone
open CoreModels SmallvecModels
open mononoke_types.sorted_vector_trie_map (SortedVectorTrieMap)
open mononoke_types.sorted_vector_trie_map.SortedVectorTrieMap (make_subtrie expand_loop)

set_option maxHeartbeats 1000000

def byteView (b : U8) : Byte := ⟨b.val, by change b.bv.toNat < 2^8; exact b.bv.isLt⟩

theorem byteView_injective : Function.Injective byteView := by
  intro a b h
  exact UScalar.eq_of_val_eq (congrArg Fin.val h)

def entryView (observe : V → W) (e : RawEntry V) : Entry W := (e.1.val.map byteView, observe e.2)

def view (observe : V → W) (t : Trie V) : RangeView W :=
  ⟨t.entries.payload.val.map (entryView observe), t.prefix.val, t.start.val, t.end.val⟩

def edgeSpan (e : Edge V) : Span := ⟨byteView e.1, e.2.start.val, e.2.end.val⟩

def edgeView (observe : V → W) (e : Edge V) : Child W := (byteView e.1, (view observe e.2).entries)

/-- Do not require `Clone` to be the identity on representation; only the value
    observable through this API must survive a successful invocation. -/
def CloneObserves (inst : Clone V) (observe : V → W) : Prop :=
  ∀ v, ∃ cloned, inst.clone v = .ok cloned ∧ observe cloned = observe v

theorem addVal (x y : Usize) (h : x.val + y.val ≤ Usize.max) :
    (x.wrapping_add y).val = x.val + y.val := by
  rw [Usize.wrapping_add_val_eq, Nat.mod_eq_of_lt]
  rw [UScalar.size_def]
  rw [← UScalar.max_USize_eq, UScalar.max_def] at h
  have hp : 0 < 2 ^ UScalarTy.Usize.numBits := by simp
  omega

theorem usizeLeMax (i : Usize) : i.val ≤ Usize.max := by
  have hi := i.hmax
  rw [← UScalar.max_USize_eq, UScalar.max_def]
  omega

private theorem resultSpec {r : Result α} {p : α → Prop} (h : WP.spec r p) :
    ∃ x, r = .ok x ∧ p x := by
  cases r with
  | ret x => exact ⟨x, rfl, (WP.spec_ok x).mp h⟩
  | vis e k => exact ((WP.spec_vis e k).mp h).elim
  | div => exact (WP.spec_div.mp h).elim

theorem addOneVal (x : Usize) (h : x.val < Usize.max) :
    (x.wrapping_add 1#usize).val = x.val + 1 := by
  change (x.wrapping_add 1#usize).val = x.val + (1#usize : Usize).val
  apply addVal
  change x.val + 1 ≤ Usize.max
  omega

theorem vectorPush (v : Vec T) (x : T) (h : v.val.length < Usize.max) :
    ∃ v', v.push x = .ok v' ∧ v'.val = v.val ++ [x] := by
  exact resultSpec (Vec.push_spec v x h)

theorem rangeIndex (t : Trie V) {obs : V → W} {stem : Key} (h : (view obs t).Valid stem) :
    ∃ s : Slice (RawEntry V),
      t.entries.payload.index (core.slice.index.SliceIndexRangeUsizeSlice (RawEntry V))
        {start := t.start, «end» := t.end} = .ok s ∧
      s.val = window t.entries.payload.val t.start.val t.end.val := by
  have hab : t.start ≤ t.end := by
    change t.start.val ≤ t.end.val
    exact h.2.start_le_stop
  have he : t.end.val ≤ t.entries.payload.slice.val.length := by
    simpa [view, Vec.val] using h.2.stop_le_length
  simp [Vec.index, core.slice.index.SliceIndexRangeUsizeSlice.index,
    hab, he, List.slice, window, Vec.val]

theorem sliceNext (s : Slice (RawEntry V)) (i : Usize) :
    let it : Iter V := ⟨⟨s, i.val⟩, i⟩
    match s.val[i.val]? with
    | none => core.iter.adapters.enumerate.IteratorEnumerate.next
        (core.iter.traits.iterator.IteratorSliceIter (RawEntry V)) it = .ok (none, it)
    | some e => ∃ j : Usize, j.val = i.val + 1 ∧
        core.iter.adapters.enumerate.IteratorEnumerate.next
          (core.iter.traits.iterator.IteratorSliceIter (RawEntry V)) it =
          .ok (some (i, e), ⟨⟨s, j.val⟩, j⟩) := by
  dsimp only
  by_cases h : i.val < s.val.length
  · rw [List.getElem?_eq_getElem h]
    have hmax : i.val + 1 ≤ Usize.max := by have := s.property; omega
    obtain ⟨j, hj, hjval⟩ := resultSpec (Usize.add_spec (x := i) (y := 1#usize) hmax)
    refine ⟨j, hjval, ?_⟩
    simp [core.iter.adapters.enumerate.IteratorEnumerate.next,
      core.slice.iter.IteratorSliceIter.next, h, hj, hjval]
    rfl
  · rw [List.getElem?_eq_none_iff.mpr (by omega)]
    simp [core.iter.adapters.enumerate.IteratorEnumerate.next,
      core.slice.iter.IteratorSliceIter.next, h]

theorem keyIndex (k : RawKey) (depth : Usize) (b : U8)
    (h : k.val[depth.val]? = some b) :
    SmallVec.index
      (keyArray U8 24#usize)
      (core.slice.index.SliceIndexUsizeSlice U8) k depth = .ok b := by
  simp [SmallVec.index,
    core.slice.index.Usize.index, Slice.index_usize, h]

theorem makeChild (inst : Clone V) (t : Trie V) (a b : Usize) :
    t.make_subtrie inst a b = .ok
      {entries := t.entries, «prefix» := t.prefix.wrapping_add 1#usize, start := a, «end» := b} := by
  simp [make_subtrie, alloc.sync.Arc.Insts.CoreCloneClone.clone, lift]

def childOf (t : Trie V) (a b : Usize) : Trie V :=
  {entries := t.entries, «prefix» := t.prefix.wrapping_add 1#usize, start := a, «end» := b}

theorem childView (obs : V → W) (t : Trie V) (key : U8) (a b : Usize)
    (hp : t.prefix.val < Usize.max) :
    edgeView obs (key, childOf t a b) = spanChild (view obs t).backing (view obs t).depth
      (edgeSpan (key, childOf t a b)) := by
  simp [edgeView, view, childOf, RangeView.entries, spanChild, edgeSpan, addOneVal _ hp]

end SortedVectorProof.Rust
