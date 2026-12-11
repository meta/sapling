/-
Copyright (c) Meta Platforms, Inc. and affiliates.

This software may be used and distributed according to the terms of the
GNU General Public License version 2.
-/

import SortedVectorTrieMap.Prelude
import SortedVectorTrieMap.ExpandLoop

namespace SortedVectorProof.Rust

open Aeneas Aeneas.Std Result
open Aeneas.Std.alloc.vec
open Aeneas.Std.core.clone
open CoreModels SmallvecModels
open mononoke_types.sorted_vector_trie_map.SortedVectorTrieMap (expand expand_loop)

set_option maxHeartbeats 3000000


abbrev relative (obs : V → W) (depth : Usize) (entries : List (RawEntry V)) : List (Entry W) :=
  project depth.val (entries.map (entryView obs))

theorem relative_length (obs : V → W) (depth : Usize) (entries : List (RawEntry V)) :
    (relative obs depth entries).length = entries.length := by simp [project]

theorem relative_drop (obs : V → W) (depth : Usize) (entries : List (RawEntry V)) (n : Nat) :
    relative obs depth (entries.drop n) = (relative obs depth entries).drop n := by simp [project]

theorem relative_of_slice (obs : V → W) (t : Trie V) (s : Slice (RawEntry V))
    (hs : s.val = window t.entries.payload.val t.start.val t.end.val) :
    relative obs t.prefix s.val = (view obs t).entries := by
  rw [hs]
  change project t.prefix.val ((window t.entries.payload.val t.start.val t.end.val).map (entryView obs)) = _
  rw [window_map]
  rfl

theorem relative_key_length (depth : Usize) (key : RawKey) :
    ((key.val.map byteView).drop depth.val).length = key.val.length - depth.val := by simp

theorem remaining_key_bound (obs : V → W) (depth : Usize) (es : List (RawEntry V))
    (h : ∀ e ∈ relative obs depth es, e.1 ≠ []) :
    ∀ e ∈ es, depth.val < e.1.val.length := by
  intro e he
  have hn := h ((e.1.val.map byteView |>.drop depth.val), obs e.2)
    (List.mem_map_of_mem (List.mem_map_of_mem he))
  have hlen := relative_key_length depth e.1
  have hp : 0 < ((e.1.val.map byteView).drop depth.val).length := List.length_pos_iff.mpr hn
  omega

theorem nonempty_prefix (depth : Usize) (es : List (RawEntry V))
    (hne : es ≠ []) (hkeys : ∀ e ∈ es, depth.val < e.1.val.length) : depth.val < Usize.max := by
  cases es with
  | nil => exact (hne rfl).elim
  | cons e es => exact lt_of_lt_of_le (hkeys e (by simp)) e.1.property

theorem labels_tagged (obs : V → W) (depth : Usize) (es : List (RawEntry V))
    (h : ∀ e ∈ es, depth.val < e.1.val.length) :
    labels depth es = (tagged (relative obs depth es)).map Prod.fst := by
  induction es with
  | nil => rfl
  | cons e es ih =>
    have he := rawByte_spec depth e (h e (by simp))
    have hd : ((e.1.val.map byteView).drop depth.val).head? = some (byteView (rawByte depth e)) := by
      rw [List.head?_eq_getElem?, List.getElem?_drop, Nat.add_zero, List.getElem?_map, he]
      rfl
    have ht := ih (fun r hr => h r (List.mem_cons_of_mem _ hr))
    simp only [labels, List.map_cons, Function.comp_apply] at ht ⊢
    change byteView (rawByte depth e) :: _ =
      (tagged (((e.1.val.map byteView).drop depth.val, obs e.2) :: relative obs depth es)).map Prod.fst
    simp only [tagged, List.filterMap_cons, hd, Option.map_some, List.map_cons]
    exact congrArg (byteView (rawByte depth e) :: ·) ht

theorem sliceSplitNil (s : Slice T) (h : s.val = []) :
    RustSlice.split_first s = .ok none :=
  CoreModels.Slice.splitFirst_nil s h

theorem sliceSplitCons (s : Slice T) (a : T) (tail : List T) (h : s.val = a :: tail) :
    ∃ r : Slice T, RustSlice.split_first s = .ok (some (a, r)) ∧ r.val = tail := by
  have bound := s.property
  rw [h, List.length_cons] at bound
  exact ⟨Slice.from tail (by omega), CoreModels.Slice.splitFirst_cons s a _ (by simp [h]), by simp⟩

/-- The `split_first` and optional root clone in generated `expand`. -/
def prepare (inst : Clone V) (t : Trie V) (s : Slice (RawEntry V)) :
    Result (Option V × Slice (RawEntry V) × Usize) := do
  let root ← RustSlice.split_first s
  match root with
  | none => ok (none, s, t.start)
  | some entry =>
    let ((key, value), rest) := entry
    do
    let len ← SmallVec.len
      (keyArray U8 24#usize) key
    if len = t.prefix then
      let cloned ← inst.clone value
      let start ← lift (t.start.wrapping_add 1#usize)
      ok (some cloned, rest, start)
    else ok (none, s, t.start)

theorem prepare_refines (inst : Clone V) (t : Trie V) (obs : V → W)
    (hclone : CloneObserves inst obs) {stem : Key} (hv : (view obs t).Valid stem)
    (s : Slice (RawEntry V)) (hslice : s.val = window t.entries.payload.val t.start.val t.end.val) :
    ∃ root rest base, prepare inst t s = .ok (root, rest, base) ∧
      root.map obs = (splitRoot (view obs t).entries).1 ∧
      relative obs t.prefix rest.val = (splitRoot (view obs t).entries).2 ∧
      base.val = dataStart (view obs t) ∧
      base.val + rest.val.length = t.end.val := by
  have hr := relative_of_slice obs t s hslice
  have hlen : s.val.length = t.end.val - t.start.val := by
    rw [hslice, window_length]
    simpa [view] using hv.2.stop_le_length
  have hstart : t.start.val ≤ t.end.val := hv.2.start_le_stop
  cases hlist : s.val with
  | nil =>
    rw [hlist] at hr
    have he : (view obs t).entries = [] := hr.symm
    refine ⟨none, s, t.start, ?_, ?_, ?_, ?_, ?_⟩
    · simp [prepare, sliceSplitNil s hlist]
    · simp [he, splitRoot]
    · simp [hlist, he, splitRoot, project]
    · change t.start.val = t.start.val + (splitRoot (view obs t).entries).1.toList.length
      simp [he, splitRoot]
    · rw [hlist] at hlen ⊢
      simp at hlen ⊢
      omega
  | cons e es =>
    rcases e with ⟨k, v⟩
    have hk : t.prefix.val ≤ k.val.length := by
      have hm : entryView obs (k, v) ∈ window (view obs t).backing t.start.val t.end.val := by
        simpa only [hslice, view, ← window_map] using
          (List.mem_map_of_mem (f := entryView obs) (show (k, v) ∈ s.val by simp [hlist]))
      obtain ⟨suffix, hh⟩ := hv.2.commonPrefix _ hm
      have hl := congrArg List.length hh
      have hp : t.prefix.val = stem.length := hv.1
      simp [entryView] at hl
      omega
    obtain ⟨r, hsplit, hrest⟩ := sliceSplitCons s (k, v) es hlist
    let relKey := (k.val.map byteView).drop t.prefix.val
    have hview : (view obs t).entries = (relKey, obs v) :: relative obs t.prefix es := by
      rw [hlist] at hr
      exact hr.symm
    by_cases hroot : Slice.len k = t.prefix
    · obtain ⟨cloned, hc, ho⟩ := hclone v
      have hkey : relKey = [] := by
        have hkp := congrArg UScalar.val hroot
        rw [Slice.len_val] at hkp
        change k.val.length = t.prefix.val at hkp
        exact List.length_eq_zero_iff.mp (by rw [show relKey.length = k.val.length - t.prefix.val from relative_key_length _ _]; omega)
      have hlt : t.start.val < Usize.max := by
        rw [hlist] at hlen
        have := usizeLeMax t.end
        simp at hlen
        omega
      have hp := addOneVal t.start hlt
      refine ⟨some cloned, r, t.start.wrapping_add 1#usize, ?_, ?_, ?_, ?_, ?_⟩
      · simp [prepare, hsplit, SmallVec.len, hroot, hc, lift]
      · simp [hview, hkey, splitRoot, ho]
      · simp [hrest, hview, hkey, splitRoot]
      · change (t.start.wrapping_add 1#usize).val = t.start.val + (splitRoot (view obs t).entries).1.toList.length
        simp [hp, hview, hkey, splitRoot]
      · rw [hp, hrest]
        rw [hlist, List.length_cons] at hlen
        omega
    · have hkey : relKey ≠ [] := by
        have hkp : k.val.length ≠ t.prefix.val := by
          intro he
          apply hroot
          exact UScalar.eq_of_val_eq (by simpa only [Slice.len_val] using he)
        have hlen := relative_key_length t.prefix k
        intro he
        change relKey.length = _ at hlen
        rw [he] at hlen
        simp at hlen
        omega
      have hsplitRoot : splitRoot (view obs t).entries = (none, (view obs t).entries) := by
        rw [hview]
        cases hh : relKey with
        | nil => exact (hkey hh).elim
        | cons b bs => rfl
      refine ⟨none, s, t.start, ?_, ?_, ?_, ?_, ?_⟩
      · simp [prepare, hsplit, SmallVec.len, hroot]
      · simp [hsplitRoot]
      · rw [hsplitRoot]; exact relative_of_slice obs t s hslice
      · change t.start.val = t.start.val + (splitRoot (view obs t).entries).1.toList.length
        simp [hsplitRoot]
      · omega

end SortedVectorProof.Rust
