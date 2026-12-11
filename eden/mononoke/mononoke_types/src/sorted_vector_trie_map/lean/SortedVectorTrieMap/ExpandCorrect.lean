/-
Copyright (c) Meta Platforms, Inc. and affiliates.

This software may be used and distributed according to the terms of the
GNU General Public License version 2.
-/

import SortedVectorTrieMap.Prelude
import SortedVectorTrieMap.ExpandPrepare

namespace SortedVectorProof.Rust

open Aeneas Aeneas.Std Result
open Aeneas.Std.alloc.vec
open Aeneas.Std.core.clone
open CoreModels SmallvecModels
open mononoke_types.sorted_vector_trie_map.SortedVectorTrieMap (expand expand_loop make_subtrie)

set_option maxHeartbeats 4000000

private theorem oneChild (t : Trie V) (b : U8) (base : Usize) :
    ∃ out : Vec (Edge V),
      (Vec.new (Edge V)).push (b, childOf t base t.end) = .ok out ∧
      out.val.map edgeSpan = [⟨byteView b, base.val, t.end.val⟩] ∧
      ∀ e ∈ out.val, MatchesChild t e := by
  obtain ⟨out, hp, hv⟩ := vectorPush (Vec.new (Edge V)) (b, childOf t base t.end)
    (by change 0 < Usize.max; scalar_tac)
  refine ⟨out, hp, ?_, ?_⟩
  · rw [hv]
    rfl
  · intro e he
    have hval : out.val = [(b, childOf t base t.end)] := hv
    rw [hval, List.mem_singleton] at he
    rw [he]
    exact childOf_matches _ _ _ _

private theorem getLast_mem {es : List α} {last : α} (h : es.getLast? = some last) : last ∈ es := by
  obtain ⟨pre, rfl⟩ := List.getLast?_eq_some_iff.mp h
  simp

private theorem reflect_eq (a b : U8) : (byteView a == byteView b) = decide (a = b) := by
  by_cases hh : a = b
  · simp [hh]
  · have hn : byteView a ≠ byteView b := fun h => hh (byteView_injective h)
    simp [hh, hn]

private theorem option_eq (a b : U8) :
    RustOption.eq PartialEqU8 (some a) (some b) =
      .ok (decide (a = b)) := by
  simp [RustOption.eq,
    core.cmp.impls.PartialEqU8.eq, liftFun2]

private def expandRemaining (inst : Clone V) (t : Trie V)
    (root : Option V) (r : Slice (RawEntry V)) (base : Usize) : Result (Out V) := do
  let empty ← RustSlice.is_empty r
  if empty then ok (.Ok (root, Vec.new (Edge V))) else
    if r.len = 1#usize then
      let first ← RustSlice.first r
      let optionKey ← RustOption.map (expectClosure inst) first t.prefix
      let key ← RustOption.expect optionKey (toStr "should have an entry as range is not empty")
      let child ← t.make_subtrie inst base t.end
      let children ← (Vec.new (Edge V)).push (key, child)
      ok (.Ok (root, children))
    else
      let first ← RustSlice.first r
      let firstKey ← RustOption.map (firstClosure inst) first t.prefix
      let last ← RustSlice.last r
      let lastKey ← RustOption.map (endClosure inst) last t.prefix
      let equal ← RustOption.eq PartialEqU8 firstKey lastKey
      if equal then
        let optionKey ← RustOption.map (expectClosure inst) first t.prefix
        let key ← RustOption.expect optionKey (toStr "should have an entry as range is not empty")
        let child ← t.make_subtrie inst base t.end
        let children ← (Vec.new (Edge V)).push (key, child)
        ok (.Ok (root, children))
      else
        let iter ← RustSlice.iter r
        let iter ← core.iter.traits.iterator.Iterator.enumerate.trait_default
          (core.iter.traits.iterator.IteratorSliceIter (RawEntry V)) iter
        let (children, key, cursor) ← expand_loop inst iter t.entries t.prefix t.start t.end
          (Vec.new (Edge V)) base none base
        match key with
        | none => ok (.Ok (root, children))
        | some prev => do
          let child ← t.make_subtrie inst cursor t.end
          let children ← children.push (prev, child)
          ok (.Ok (root, children))

private theorem expand_eq (inst : Clone V) (t : Trie V) (s : Slice (RawEntry V))
    (hs : t.entries.payload.index (core.slice.index.SliceIndexRangeUsizeSlice (RawEntry V))
          { start := t.start, «end» := t.end } = .ok s) :
    expand inst t = (do
      let (root, rest, base) ← prepare inst t s
      expandRemaining inst t root rest base) := by
  unfold expand
  simp only [alloc.sync.Arc.Insts.CoreOpsDerefDeref.deref, bind_ok, hs]
  unfold prepare expandRemaining
  simp only [Std.bind_assoc]
  rfl

/-- Equality against the generated function, before converting concrete child
    coordinates to their list observations. -/
theorem expand_refines_shape (inst : Clone V) (t : Trie V) (obs : V → W)
    (hclone : CloneObserves inst obs) {stem : Key} (hv : (view obs t).Valid stem) :
    ∃ (root : Option V) (children : Vec (Edge V)),
      expand inst t = .ok (.Ok (root, children)) ∧
      root.map obs = (expandShape (view obs t)).1 ∧
      children.val.map edgeSpan = (expandShape (view obs t)).2 ∧
      ∀ e ∈ children.val,
        edgeView obs e = spanChild (view obs t).backing (view obs t).depth (edgeSpan e) := by
  obtain ⟨s, hs, hslice⟩ := rangeIndex t hv
  obtain ⟨root, rest, base, hprep, hroot, hrest, hbase, hstop⟩ :=
    prepare_refines inst t obs hclone hv s hslice
  have hsorted := relative_sorted hv.2
  rw [← hv.1] at hsorted
  change (view obs t).entries.Pairwise _ at hsorted
  have hkeys : ∀ e ∈ rest.val, t.prefix.val < e.1.val.length :=
    remaining_key_bound obs t.prefix rest.val (hrest ▸ (splitRoot_correct _ hsorted).2.2.2)
  have hlabels := labels_tagged obs t.prefix rest.val hkeys
  rw [hrest] at hlabels
  have hspans : (expandShape (view obs t)).2 = spans base.val (labels t.prefix rest.val) := by
    unfold expandShape remaining
    rw [hbase, hlabels]
  have hroot' : root.map obs = (expandShape (view obs t)).1 := hroot
  rw [expand_eq inst t s hs, hprep, bind_ok]
  change ∃ (r : Option V) (cs : Vec (Edge V)),
    expandRemaining inst t root rest base = .ok (.Ok (r, cs)) ∧ _
  unfold expandRemaining
  cases hr : rest.val with
  | nil =>
    refine ⟨root, Vec.new (Edge V), ?_, hroot', ?_, ?_⟩
    · simp [RustSlice.is_empty, hr]
    · rw [hspans, hr]
      rfl
    · change ∀ e ∈ ([] : List (Edge V)), _
      simp
  | cons first tail =>
    have hnone : rest.val ≠ [] := by simp [hr]
    have hp := nonempty_prefix t.prefix rest.val hnone hkeys
    have hfmem : first ∈ rest.val := by simp [hr]
    let byte := rawByte t.prefix first
    have hfirst := keyIndex first.1 t.prefix byte (rawByte_spec t.prefix first (hkeys first hfmem))
    have hfirst' : RustSlice.first rest = .ok (some first) := by simp [RustSlice.first, hr]
    have expectMap : RustOption.map (expectClosure inst) (some first) t.prefix = .ok (some byte) := by
      rcases first with ⟨k, v⟩
      simp [RustOption.map,
        ExpectClosure.call_once, hfirst]
    obtain ⟨out, hout, houtspan, hm⟩ := oneChild t byte base
    have hempty : RustSlice.is_empty rest = .ok false := by simp [RustSlice.is_empty, hr]
    rw [hempty, bind_ok]
    have hsingle : rest.len = 1#usize ↔ tail = [] := by
      constructor
      · intro h
        have h := congrArg UScalar.val h
        change rest.len.val = 1 at h
        rw [Slice.len_val] at h
        change rest.val.length = 1 at h
        rw [hr] at h
        simpa using h
      · intro h
        apply UScalar.eq_of_val_eq
        change rest.len.val = 1
        rw [Slice.len_val]
        simp [hr, h]
    by_cases hs1 : rest.len = 1#usize
    · refine ⟨root, out, ?_, hroot', ?_, fun e he => matches_view obs t e (hm e he) hp⟩
      · have hpush := hout
        simp only [childOf] at hpush
        simp [hs1, hfirst', expectMap, RustOption.expect, ofOption, makeChild, hpush]
      · have ht := hsingle.mp hs1
        have he : base.val + 1 = t.end.val := by simpa [hr, ht] using hstop
        simp [houtspan, hspans, hr, ht, labels, spans, he, byte]
    · have ht : tail ≠ [] := fun h => hs1 (hsingle.mpr h)
      obtain ⟨last, hlast⟩ : ∃ last, rest.val.getLast? = some last := by
        cases hh : rest.val.getLast? with
        | none => exact (hnone (List.getLast?_eq_none_iff.mp hh)).elim
        | some a => exact ⟨a, rfl⟩
      let lastByte := rawByte t.prefix last
      have hlastIndex := keyIndex last.1 t.prefix lastByte (rawByte_spec t.prefix last (hkeys last (getLast_mem hlast)))
      have hlast' : RustSlice.last rest = .ok (some last) := by simp [RustSlice.last, hlast]
      have hlastLabel : (labels t.prefix rest.val).getLast? = some (byteView lastByte) := by
        simp [labels, List.getLast?_map, hlast, lastByte]
      have hlabelCons : labels t.prefix rest.val = byteView byte :: labels t.prefix tail := by
        simp [labels, hr, byte]
      have hlastLabel' : (byteView byte :: labels t.prefix tail).getLast? = some (byteView lastByte) :=
        hlabelCons ▸ hlastLabel
      have hnotEmptyLabel : (labels t.prefix tail).isEmpty = false := by simpa [labels] using ht
      have hfast : ∀ xs, (labels t.prefix rest.val) = byteView byte :: xs →
          (xs.isEmpty || (labels t.prefix rest.val).getLast? == some (byteView byte)) = decide (byte = lastByte) := by
        intro xs hx
        have he : xs = labels t.prefix tail := (List.cons.inj (hlabelCons.symm.trans hx)).2.symm
        subst xs
        by_cases hh : byte = lastByte
        · simp [hnotEmptyLabel, hlastLabel, hh]
        · have hn : byteView lastByte ≠ byteView byte := fun h => hh (byteView_injective h).symm
          simp [hnotEmptyLabel, hlastLabel, hh, hn]
      have firstMap : RustOption.map (firstClosure inst) (some first) t.prefix = .ok (some byte) := by
        rcases first with ⟨k, v⟩
        simp [RustOption.map,
          FirstClosure.call_once, hfirst]
      have lastMap : RustOption.map (endClosure inst) (some last) t.prefix = .ok (some lastByte) := by
        rcases last with ⟨k, v⟩
        simp [RustOption.map,
          EndClosure.call_once, hlastIndex]
      rw [ite_eq_right (fun h => (hs1 h).elim), hfirst', bind_ok, firstMap, bind_ok,
        hlast', bind_ok, lastMap, bind_ok, option_eq, bind_ok]
      by_cases hb : byte = lastByte
      · refine ⟨root, out, ?_, hroot', ?_, fun e he => matches_view obs t e (hm e he) hp⟩
        · have hpush := hout
          simp only [childOf, hb] at hpush
          simp [hb, expectMap, RustOption.expect, ofOption, makeChild, hpush]
        · have hf := hfast _ hlabelCons
          rw [hlabelCons] at hf
          have hf' : ((labels t.prefix tail).isEmpty ||
              (byteView byte :: labels t.prefix tail).getLast? == some (byteView byte)) = true := by
            simpa only [hb, decide_true, eq_self] using hf
          have hl : base.val + (byteView byte :: labels t.prefix tail).length = t.end.val := by
            rw [← hlabelCons]
            simpa [labels] using hstop
          rw [hspans, houtspan, hlabelCons, spans, hf']
          simp only [eq_self, ite_true, hl]
      · let acc := Vec.new (Edge V)
        obtain ⟨cs, hcs, hcspan, hmatch⟩ := loop_refines inst t rest base 0#usize acc none base rest.val
          (by rfl) (by simp) (by simpa using hstop) hkeys
          (by change 0 + rest.val.length + 0 ≤ Usize.max; simp)
          (by change ∀ e ∈ ([] : List (Edge V)), _; simp)
        refine ⟨root, cs, ?_, hroot', ?_, fun e he => matches_view obs t e (hmatch e he) hp⟩
        · simp only [hb, decide_false, Bool.false_eq_true, ite_false, RustSlice.iter,
            core.iter.traits.iterator.Iterator.enumerate.trait_default,
            core.iter.traits.iterator.Iterator.enumerate.default, bind_ok]
          calc
            _ = (do
              let xs ← (do
                let r ← expand_loop inst (⟨⟨rest, (0#usize : Usize).val⟩, 0#usize⟩ : Iter V)
                  t.entries t.prefix t.start t.end acc base none base
                match r with
                | (finished, pend, cursor) => flush inst t finished pend cursor)
              ok (.Ok (root, xs))) := by
                simp only [Std.bind_assoc]
                congr 1
                funext r
                rcases r with ⟨xs, key, start⟩
                cases key <;> simp [flush]
            _ = _ := by
              have h := congrArg (fun r : Result (Vec (Edge V)) =>
                Std.bind r (fun xs => ok (.Ok (root, xs) : Out V))) hcs
              simpa only [bind_ok, bind_tc_eq, Std.bind_assoc] using h
        · have he : t.end.val = base.val + (labels t.prefix rest.val).length := by simpa [labels] using hstop.symm
          rw [hcspan, hspans, he]
          simp only [acc, Vec.new, Vec.val, pendingView,
            Option.map_none]
          apply loopSpans_start
          intro b bs hh
          have hcons := (List.cons.inj (hlabelCons.symm.trans hh)).1
          cases hcons
          simpa [hb] using hfast _ hh

/-- The exact configured Rust `expand` succeeds and its observations satisfy the
    declarative sorted, disjoint, complete one-byte partition contract. -/
theorem expand_correct (inst : Clone V) (t : Trie V) (obs : V → W)
    (hclone : CloneObserves inst obs) {stem : Key} (hv : (view obs t).Valid stem) :
    ∃ (root : Option V) (children : Vec (Edge V)),
      expand inst t = .ok (.Ok (root, children)) ∧
      Expands (view obs t).entries (root.map obs, children.val.map (edgeView obs)) := by
  obtain ⟨root, children, he, hr, hspans, hc⟩ := expand_refines_shape inst t obs hclone hv
  refine ⟨root, children, he, ?_⟩
  have hview : children.val.map (edgeView obs) =
      (children.val.map edgeSpan).map (spanChild (view obs t).backing (view obs t).depth) := by
    rw [List.map_map]
    exact List.map_congr_left hc
  rw [hr, hview, hspans]
  exact expandShape_correct _ hv

open Lean Elab Command in
run_cmd do
  let axioms ← liftCoreM (collectAxioms ``expand_correct)
  for axiomName in axioms do
    unless [``propext, ``Classical.choice, ``Quot.sound].contains axiomName do
      throwError "unexpected axiom: {axiomName}"

#print axioms expand_correct

end SortedVectorProof.Rust
