/-
Copyright (c) Meta Platforms, Inc. and affiliates.

This software may be used and distributed according to the terms of the
GNU General Public License version 2.
-/

import SortedVectorTrieMap.Prelude
import SortedVectorTrieMap.Primitives

namespace SortedVectorProof.Rust

open Aeneas Aeneas.Std Result ControlFlow
open Aeneas.Std.alloc.vec
open Aeneas.Std.core.clone
open CoreModels SmallvecModels
open mononoke_types.sorted_vector_trie_map.SortedVectorTrieMap (expand_loop)

set_option maxHeartbeats 2000000

def rawByte (depth : Usize) (e : RawEntry V) : U8 := e.1.val[depth.val]?.getD 0#u8

def labels (depth : Usize) (entries : List (RawEntry V)) : List Byte :=
  entries.map (byteView ∘ rawByte depth)

theorem rawByte_spec (depth : Usize) (e : RawEntry V) (h : depth.val < e.1.val.length) :
    e.1.val[depth.val]? = some (rawByte depth e) := by
  simp [rawByte, List.getElem?_eq_getElem h]

def MatchesChild (t : Trie V) (edge : Edge V) : Prop :=
  edge.2.entries.payload = t.entries.payload ∧ edge.2.prefix = t.prefix.wrapping_add 1#usize

theorem childOf_matches (t : Trie V) (key : U8) (a b : Usize) : MatchesChild t (key, childOf t a b) :=
  ⟨rfl, rfl⟩

theorem edgeSpan_childOf (t : Trie V) (key : U8) (a b : Usize) :
    edgeSpan (key, childOf t a b) = ⟨byteView key, a.val, b.val⟩ := rfl

theorem matches_view (obs : V → W) (t : Trie V) (edge : Edge V)
    (h : MatchesChild t edge) (hp : t.prefix.val < Usize.max) :
    edgeView obs edge = spanChild (view obs t).backing (view obs t).depth (edgeSpan edge) := by
  simp only [edgeView, view, RangeView.entries, spanChild, edgeSpan, h.1, h.2, addOneVal _ hp]

def pendingView (key : Option U8) (start : Usize) : Option (Byte × Nat) :=
  key.map fun b => (byteView b, start.val)

/-- This is the continuation in the generated `expand`, factored here so the
    loop can be proved with final-flush semantics and no open postcondition. -/
def flush (inst : Clone V) (t : Trie V)
    (children : Vec (Edge V)) (key : Option U8) (start : Usize) :
    Result (Vec (Edge V)) :=
  match key with
  | none => .ok children
  | some byte => do
    let child ← t.make_subtrie inst start t.end
    children.push (byte, child)

theorem loop_eq (inst : Clone V) (it : Iter V) (t : Trie V)
    (children : Vec (Edge V)) (base : Usize) (key : Option U8) (start : Usize) :
    expand_loop inst it t.entries t.prefix t.start t.end children base key start =
      loop (fun (it, children, key, start) =>
        expand_loop.body inst t.entries t.prefix t.start t.end base it children key start)
        (it, children, key, start) := by
  unfold expand_loop
  simp

theorem loop_refines (inst : Clone V) (t : Trie V) (s : Slice (RawEntry V))
    (base count : Usize) (children : Vec (Edge V)) (key : Option U8) (start : Usize)
    (todo : List (RawEntry V))
    (htodo : s.val.drop count.val = todo)
    (hindex : count.val ≤ s.val.length)
    (hend : base.val + count.val + todo.length = t.end.val)
    (hkeys : ∀ e ∈ todo, t.prefix.val < e.1.val.length)
    (hsize : children.val.length + todo.length + key.toList.length ≤ Usize.max)
    (hchildren : ∀ e ∈ children.val, MatchesChild t e) :
    ∃ out,
      (do
        let (finished, pend, cursor) ← expand_loop inst (⟨⟨s, count.val⟩, count⟩ : Iter V)
          t.entries t.prefix t.start t.end children base key start
        flush inst t finished pend cursor) = .ok out ∧
      out.val.map edgeSpan = children.val.map edgeSpan ++
        loopSpans t.end.val (base.val + count.val) (pendingView key start) (labels t.prefix todo) ∧
      ∀ e ∈ out.val, MatchesChild t e := by
  induction todo generalizing count children key start with
  | nil =>
    have hget : s.val[count.val]? = none := by
      have hl := congrArg List.length htodo
      simp only [List.length_drop, List.length_nil] at hl
      exact List.getElem?_eq_none_iff.mpr (by omega)
    have hn := sliceNext s count
    dsimp only at hn
    rw [hget] at hn
    have hbody : expand_loop.body inst t.entries t.prefix t.start t.end base
        (⟨⟨s, count.val⟩, count⟩ : Iter V) children key start =
        .ok (.done (children, key, start)) := by
      unfold expand_loop.body
      rw [hn, bind_ok]
      rfl
    rw [loop_eq, loop.eq_def]
    dsimp only
    rw [hbody]
    simp only [bind_ok, bind_tc_ok]
    cases key with
    | none => exact ⟨children, rfl, by simp [pendingView, loopSpans, finishSpans, labels], hchildren⟩
    | some b =>
      have hcap : children.val.length < Usize.max := by simp at hsize; omega
      obtain ⟨out, hout, hval⟩ := vectorPush children (b, childOf t start t.end) hcap
      refine ⟨out, ?_, ?_, ?_⟩
      · simpa [flush, makeChild, childOf] using hout
      · simp [hval, pendingView, loopSpans, finishSpans, labels, edgeSpan_childOf]
      · intro e he
        rw [hval, List.mem_append, List.mem_singleton] at he
        rcases he with he | rfl
        · exact hchildren e he
        · exact childOf_matches _ _ _ _
  | cons e rest ih =>
    have hget : s.val[count.val]? = some e := by
      have hh := congrArg List.head? htodo
      rw [List.head?_eq_getElem?, List.getElem?_drop, Nat.add_zero] at hh
      exact hh
    have hn := sliceNext s count
    dsimp only at hn
    rw [hget] at hn
    obtain ⟨next, hnext, hn⟩ := hn
    have htail : s.val.drop next.val = rest := by
      rw [hnext, ← List.drop_drop, htodo]
      rfl
    have hi : next.val ≤ s.val.length := by
      have hl := congrArg List.length htodo
      simp only [List.length_drop, List.length_cons] at hl
      omega
    have hend' : base.val + next.val + rest.length = t.end.val := by
      simp only [List.length_cons] at hend
      omega
    have hk : ∀ r ∈ rest, t.prefix.val < r.1.val.length :=
      fun r hr => hkeys r (List.mem_cons_of_mem _ hr)
    let b := rawByte t.prefix e
    have hb := keyIndex e.1 t.prefix b (rawByte_spec t.prefix e (hkeys e (by simp)))
    let i := base.wrapping_add count
    have hiv : i.val = base.val + count.val := by
      have hmax := usizeLeMax t.end
      apply addVal
      omega
    have hbody : expand_loop.body inst t.entries t.prefix t.start t.end base
        (⟨⟨s, count.val⟩, count⟩ : Iter V) children key start =
        (match key with
        | none => .ok (.cont (⟨⟨s, next.val⟩, next⟩, children, some b, i))
        | some prev => if b = prev then .ok (.cont (⟨⟨s, next.val⟩, next⟩, children, key, start))
          else do
            let cs ← children.push (prev, childOf t start i)
            ok (.cont (⟨⟨s, next.val⟩, next⟩, cs, some b, i))) := by
      unfold expand_loop.body
      rw [hn, bind_ok]
      rcases e with ⟨k, v⟩
      change (do
        let key' ← SmallVec.index
          (keyArray U8 24#usize)
          (core.slice.index.SliceIndexUsizeSlice U8) k t.prefix
        _) = _
      rw [hb]
      cases key with
      | none => simp [lift, i]
      | some prev =>
        by_cases hh : b = prev <;> simp [hh, lift, i, makeChild, childOf]
    rw [loop_eq, loop.eq_def]
    dsimp only
    rw [hbody]
    cases key with
    | none =>
      have hcap : children.val.length + rest.length + (some b).toList.length ≤ Usize.max := by
        simp at hsize ⊢; omega
      obtain ⟨out, hout, hspan, hmatch⟩ := ih next children (some b) i htail hi hend' hk hcap hchildren
      refine ⟨out, ?_, ?_, hmatch⟩
      · simpa only [lift, bind_ok, loop_eq] using hout
      · simpa [labels, pendingView, loopSpans, b, hiv, hnext, Nat.add_assoc] using hspan
    | some prev =>
      by_cases heq : b = prev
      · have hcap : children.val.length + rest.length + (some prev).toList.length ≤ Usize.max := by
          simp at hsize ⊢; omega
        obtain ⟨out, hout, hspan, hmatch⟩ := ih next children (some prev) start htail hi hend' hk hcap hchildren
        refine ⟨out, ?_, ?_, hmatch⟩
        · simpa only [heq, ite_true, bind_ok, loop_eq] using hout
        · have hv : byteView (rawByte t.prefix e) = byteView prev := congrArg byteView heq
          simpa [labels, pendingView, loopSpans, hv, hnext, Nat.add_assoc] using hspan
      · have hne : b ≠ prev := heq
        have hcap : children.val.length < Usize.max := by simp at hsize; omega
        obtain ⟨children', hpush, hval⟩ := vectorPush children (prev, childOf t start i) hcap
        have hm : ∀ e ∈ children'.val, MatchesChild t e := by
          intro e he
          rw [hval, List.mem_append, List.mem_singleton] at he
          rcases he with he | rfl
          · exact hchildren e he
          · exact childOf_matches _ _ _ _
        have hcap' : children'.val.length + rest.length + (some b).toList.length ≤ Usize.max := by
          simp [hval] at hsize ⊢; omega
        obtain ⟨out, hout, hspan, hmatch⟩ := ih next children' (some b) i htail hi hend' hk hcap' hm
        refine ⟨out, ?_, ?_, hmatch⟩
        · simpa only [hne, ite_false, bind_ok, hpush, loop_eq] using hout
        · have hne' : byteView (rawByte t.prefix e) ≠ byteView prev := fun h => hne (byteView_injective h)
          simpa [hval, labels, pendingView, loopSpans, edgeSpan_childOf, hne', hiv,
            hnext, Nat.add_assoc] using hspan

end SortedVectorProof.Rust
