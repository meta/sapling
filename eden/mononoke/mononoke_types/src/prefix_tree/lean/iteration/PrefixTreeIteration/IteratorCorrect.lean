/-
Copyright (c) Meta Platforms, Inc. and affiliates.

This software may be used and distributed according to the terms of the
GNU General Public License version 2.
-/
import PrefixTreeIteration.Prelude

namespace Mononoke.PrefixTreeIteration

open Aeneas Aeneas.Std Result ControlFlow mononoke_types
open AllocModels CoreModels SmallvecModels
open Aeneas.Std.alloc.vec
open _root_.alloc.collections.btree.map

set_option maxHeartbeats 1000000

private theorem vec_eq {T : Type} (v w : Vec T) (h : v.val = w.val) : v = w := by
  cases v with | mk v =>
  cases w with | mk w =>
  have hv : v.val = w.val := h
  have e : v = w := Slice.ext _ _ hv
  cases e
  rfl

theorem intoIter_spec (t : Tree V) :
    ∃ s, intoIter t = ok s ∧ s.prefixes.val = [t.prefix] ∧ s.value = t.value ∧
      s.stack.val = [⟨t.edges.entries⟩] := by
  unfold intoIter FromTree.into_iter
  simp [MapIter.into_iter,
    alloc.slice.Slice.into_vec, lift, Array.to_slice, Vec.val]

private theorem loop_eq (s : State V) : loopFn s = loop body s := by rfl

private theorem body_exhausted (s : State V) (hv : s.value = none) (hs : s.stack.val = []) :
    body s = ok (.done (none, s.prefixes, none, s.stack)) := by
  unfold body TreeIter.body
  have hs' : s.stack.slice.val = [] := hs
  simp [hv, hs', Vec.deref_mut,
    RustSlice.last_mut, MutOption.branch,
    RustOption.from_residual,
    core.intrinsics.assume, read_discriminant, lift]

/-- Once the traversal has no pending value and no stack, the real `next` returns
    `None` and leaves the state unchanged. -/
theorem next_exhausted (s : State V) (hv : s.value = none) (hs : s.stack.val = []) :
    next s = ok (none, s) := by
  unfold next TreeIter.next
  change (do let (o, p, val, es) ← loopFn s; ok (o, (⟨p, val, es⟩ : State V))) = _
  rw [loop_eq, loop.eq_def, body_exhausted s hv hs]
  cases s
  simp_all

private theorem fold_visits {T B F : Type} (f : core.ops.function.FnMut F (B × T) B)
    (it : core.slice.iter.Iter T) (acc : B) (closure : F) :
    core.slice.iter.Iter.Insts.CoreIterTraitsIteratorIteratorSharedAT.fold f it acc closure =
      (do
        let (out, _) ← (it.slice.val.drop it.i).foldlM (fun (state : B × F) e =>
          f.call_mut state.2 (state.1, e)) (acc, closure)
        ok out) := rfl

/-- The key that the stem segments from the root spell. -/
def bytes (segments : List Stem) : List U8 := segments.flatMap Slice.val

private theorem fold_key (segments : List Stem) (acc : Stem)
    (h : (acc.val ++ bytes segments).length ≤ Usize.max) :
    ∃ out, (segments.foldlM (fun (state : Stem × Unit) (segment : Stem) =>
        FoldStem.call_mut (V := V)
          state.2 (state.1, segment)) (acc, ())) = ok (out, ()) ∧
      out.val = acc.val ++ bytes segments := by
  induction segments generalizing acc with
  | nil => exact ⟨acc, rfl, by simp [bytes]⟩
  | cons x xs ih =>
    have hb : acc.val.length + x.val.length ≤ Usize.max := by
      simp [bytes] at h
      omega
    let accum : Stem := Slice.from (acc.val ++ x.val) (by simpa using hb)
    have ha : accum.val ++ bytes xs = acc.val ++ bytes (x :: xs) := by
      simp [accum, bytes, List.append_assoc]
    obtain ⟨out, hout, hval⟩ := ih accum (by simpa [ha] using h)
    refine ⟨out, ?_, hval.trans ha⟩
    simp only [List.foldlM_cons]
    change (do
      let b ← FoldStem.call_mut
        (V := V) () (acc, x)
      _) = _
    have hcall : FoldStem.call_mut (V := V) () (acc, x) = ok (accum, ()) := by
      simp [FoldStem.call_mut, SmallVec.deref, SmallVec.extend_from_slice, hb, accum]
    rw [hcall]
    simpa only [bind_tc_ok] using hout

/-- The actual Rust fold contributes every ancestor segment in root-to-leaf order. -/
theorem next_value (s : State V) (v : V) (hv : s.value = some v)
    (h : (bytes s.prefixes.val).length ≤ Usize.max) :
    ∃ key, next s = ok (some (key, v), { s with value := none }) ∧
      key.val = bytes s.prefixes.val := by
  let empty : Stem := Slice.from [] (by simp)
  obtain ⟨key, hfold, hkey⟩ := fold_key (V := V) s.prefixes.val empty (by simpa [empty] using h)
  refine ⟨key, ?_, by simpa [empty] using hkey⟩
  unfold next TreeIter.next
  change (do let (o, p, val, es) ← loopFn s; ok (o, (⟨p, val, es⟩ : State V))) = _
  rw [loop_eq, loop.eq_def]
  unfold body TreeIter.body
  have hfold' := hfold
  change List.foldlM _ ((Slice.from [] _ : Stem), ()) s.prefixes.slice.val = ok (key, ()) at hfold'
  simp [hv, SmallVec.new, RustSlice.iter, Vec.deref, fold_visits,
    Vec.val, lift, hfold']

private theorem next_of_continue (s t : State V) (h : body s = ok (.cont t)) : next s = next t := by
  have hlo : loop body s = loop body t := by
    conv_lhs => rw [loop.eq_def, h]
    simp
  have hl : loopFn s = loopFn t := by simpa only [loop_eq] using hlo
  unfold next TreeIter.next
  rw [show TreeIter.next_loop s = TreeIter.next_loop t from hl]

private theorem last_mut_snoc {T : Type} (s : Slice T) (xs : List T) (x : T)
    (h : s.val = xs ++ [x]) :
    RustSlice.last_mut s = ok (some x, fun y =>
      match y with | none => s | some x' => s.setAtNat xs.length x') := by
  simp [RustSlice.last_mut, h]
  funext y
  cases y <;> rfl

private theorem writeback_snoc {T : Type} (s : Slice T) (xs : List T) (x x' : T)
    (h : s.val = xs ++ [x]) :
    (s.setAtNat xs.length x').val = xs ++ [x'] := by
  simp [Slice.setAtNat, h]

private theorem pop_values {T : Type} (v : Vec T) (xs : List T) (x : T)
    (h : v.val = xs ++ [x]) :
    ∃ w, Vec.pop Global v = ok (some x, w) ∧ w.val = xs := by
  unfold Vec.pop
  simp [h]

/-- With no pending value and a spent top iterator, the actual loop removes the
    matching frames and continues without emitting an entry. -/
theorem next_pop (s : State V) (prefixes : List Stem) (stem : Stem) (stack : List (Edges V))
    (hv : s.value = none) (hp : s.prefixes.val = prefixes ++ [stem])
    (hs : s.stack.val = stack ++ [⟨[]⟩]) :
    ∃ t, next s = next t ∧ t.value = none ∧ t.prefixes.val = prefixes ∧ t.stack.val = stack := by
  obtain ⟨p, hpop, hp'⟩ := pop_values s.prefixes prefixes stem hp
  obtain ⟨es, hdrop, hs'⟩ := pop_values s.stack stack ⟨[]⟩ hs
  refine ⟨⟨p, none, es⟩, ?_, rfl, hp', hs'⟩
  apply next_of_continue
  unfold body TreeIter.body
  have hlast := last_mut_snoc s.stack.slice stack ⟨[]⟩ hs
  have hwrite := writeback_snoc s.stack.slice stack (⟨[]⟩ : Edges V) ⟨[]⟩ hs
  have heq : ({ slice := s.stack.slice.setAtNat stack.length ⟨[]⟩ } : Vec (Edges V)) = s.stack :=
    vec_eq _ _ (hwrite.trans hs.symm)
  simp [hv, Vec.deref_mut, hlast, lift,
    MutOption.branch,
    MapIter.next, hpop, heq, hdrop]

private theorem push_values {T : Type} (v : Vec T) (x : T)
    (h : v.val.length < Usize.max) :
    ∃ w, v.push x = ok w ∧ w.val = v.val ++ [x] := by
  unfold Vec.push
  simp [h, List.concat_eq_append]

/-- Descending advances the parent's ordered cursor before pushing the child;
    the child stem starts with its incoming byte. -/
theorem next_descend (s : State V) (prefixes : List Stem) (stack : List (Edges V))
    (byte : U8) (child : Tree V) (rest : List (U8 × Tree V))
    (hv : s.value = none) (hp : s.prefixes.val = prefixes)
    (hs : s.stack.val = stack ++ [⟨(byte, child) :: rest⟩])
    (hstem : child.prefix.val.length < Usize.max)
    (hpCap : prefixes.length < Usize.max) (hsCap : s.stack.val.length < Usize.max) :
    ∃ t stem, next s = next t ∧ t.value = child.value ∧
      stem.val = byte :: child.prefix.val ∧ t.prefixes.val = prefixes ++ [stem] ∧
      t.stack.val = stack ++ [⟨rest⟩, ⟨child.edges.entries⟩] := by
  let stem : Stem := Slice.from (byte :: child.prefix.val) (by simpa using hstem)
  have hstem' : stem.val = byte :: child.prefix.val := by simp [stem]
  have hinsert : SmallVec.insert (Array.Insts.SmallvecArray U8 24#usize)
      child.prefix 0#usize byte = ok stem := by
    simp [SmallVec.insert, hstem, stem]
  have hpc : s.prefixes.val.length < Usize.max := hp ▸ by exact hpCap
  have hlast := last_mut_snoc s.stack.slice stack ⟨(byte, child) :: rest⟩ hs
  let changed : Vec (Edges V) := ⟨s.stack.slice.setAtNat stack.length ⟨rest⟩⟩
  have hwrite : changed.val = stack ++ [⟨rest⟩] :=
    writeback_snoc s.stack.slice stack ⟨(byte, child) :: rest⟩ ⟨rest⟩ hs
  have hsc : changed.val.length < Usize.max := by
    rw [hs] at hsCap
    simpa [hwrite] using hsCap
  obtain ⟨p, hpush, hp'⟩ := push_values s.prefixes stem hpc
  obtain ⟨es, hpush', hs'⟩ := push_values changed (⟨child.edges.entries⟩ : Edges V) hsc
  refine ⟨⟨p, child.value, es⟩, stem, ?_, rfl, hstem', ?_, ?_⟩
  · apply next_of_continue
    unfold body TreeIter.body
    change ({ slice := s.stack.slice.setAtNat stack.length ⟨rest⟩ } : Vec (Edges V)).push
      ⟨child.edges.entries⟩ = ok es at hpush'
    simp [hv, Vec.deref_mut, hlast, lift,
      MutOption.branch,
      MapIter.next,
      MapIter.into_iter,
      hinsert, hpush, hpush']
  · simpa [hp] using hp'
  · simpa [hwrite, List.append_assoc] using hs'


/-- A logical frontier stores the ancestor stem segments and the ordered,
    not-yet-visited siblings of each active node. -/
structure Frontier (V : Type) where
  prefixes : List Stem
  value : Option V
  stack : List (List (U8 × Tree V))

abbrev Entry (V : Type) := List U8 × V

def view (s : State V) : Frontier V :=
  ⟨s.prefixes.val, s.value, s.stack.val.map (IntoIter.remaining)⟩

/-- Ordered DFS of a finite frontier. Bounds describe the allocation-free
    abstraction, which still checks representable lengths. -/
inductive Visits : Frontier V → List (Entry V) → Prop where
  | exhausted (prefixes) : Visits ⟨prefixes, none, []⟩ []
  | emit (prefixes value stack out) (keyFits : (bytes prefixes).length ≤ Usize.max) :
      Visits ⟨prefixes, none, stack⟩ out →
      Visits ⟨prefixes, some value, stack⟩ ((bytes prefixes, value) :: out)
  | pop (prefixes stem stack out) : Visits ⟨prefixes, none, stack⟩ out →
      Visits ⟨prefixes ++ [stem], none, stack ++ [[]]⟩ out
  | descend (prefixes stack byte child siblings out)
      (stemFits : child.prefix.val.length < Usize.max)
      (prefixesFit : prefixes.length < Usize.max)
      (stackFits : stack.length + 1 < Usize.max) :
      Visits ⟨prefixes ++ [Slice.from (byte :: child.prefix.val) (by simpa using stemFits)],
        child.value, stack ++ [siblings, child.edges.entries]⟩ out →
      Visits ⟨prefixes, none, stack ++ [(byte, child) :: siblings]⟩ out

private theorem stack_from_view (s : State V) (es : List (List (U8 × Tree V)))
    (h : (view s).stack = es) :
    s.stack.val = es.map (IntoIter.mk) := by
  rw [← h]
  simp [view, List.map_map, Function.comp_def]

def NextSpec (s : State V) (out : List (Entry V)) : Prop :=
  match out with
  | [] => ∃ t, next s = ok (none, t) ∧ next t = ok (none, t)
  | (key, value) :: tail =>
    ∃ bytes' t, next s = ok (some (bytes', value), t) ∧ bytes'.val = key ∧ Visits (view t) tail

private theorem nextSpec_replace {s t : State V} {out : List (Entry V)}
    (eq : next s = next t) (h : NextSpec t out) : NextSpec s out := by
  cases out with
  | nil => simpa only [NextSpec, eq] using h
  | cons entry tail => cases entry; simpa only [NextSpec, eq] using h

/-- Each actual call returns the next ordered entry and an iterator satisfying
    the same relation for the remaining entries; an empty stream is exhausted. -/
theorem next_visits {f : Frontier V} {out : List (Entry V)} (visits : Visits f out)
    (s : State V) (hv : view s = f) : NextSpec s out := by
  induction visits generalizing s with
  | exhausted prefixes =>
    have hn : s.value = none := congrArg Frontier.value hv
    have hs := stack_from_view s [] (congrArg Frontier.stack hv)
    exact ⟨s, next_exhausted s hn hs, next_exhausted s hn hs⟩
  | emit prefixes value stack out keyFits remaining _ =>
    have hk : s.prefixes.val = prefixes := congrArg Frontier.prefixes hv
    have hn : s.value = some value := congrArg Frontier.value hv
    obtain ⟨key, result, keyEq⟩ := next_value s value hn (by simpa [hk] using keyFits)
    refine ⟨key, { s with value := none }, result, by simpa [hk] using keyEq, ?_⟩
    have hstack : (view s).stack = stack := congrArg Frontier.stack hv
    have eq : view { s with value := none } = ⟨prefixes, none, stack⟩ := by
      change Frontier.mk s.prefixes.val none (view s).stack = _
      simp [hk, hstack]
    rw [eq]
    exact remaining
  | pop prefixes stem stack out remaining ih =>
    have hn : s.value = none := congrArg Frontier.value hv
    have hp : s.prefixes.val = prefixes ++ [stem] := congrArg Frontier.prefixes hv
    have hs := stack_from_view s (stack ++ [[]]) (congrArg Frontier.stack hv)
    simp only [List.map_append, List.map_cons, List.map_nil] at hs
    obtain ⟨t, step, value, pref, st⟩ := next_pop s prefixes stem _ hn hp hs
    have eq : view t = ⟨prefixes, none, stack⟩ := by
      simp [view, value, pref, st, List.map_map, Function.comp_def]
    exact nextSpec_replace step (ih t eq)
  | descend prefixes stack byte child siblings out stemFits prefixesFit stackFits remaining ih =>
    have hn : s.value = none := congrArg Frontier.value hv
    have hp : s.prefixes.val = prefixes := congrArg Frontier.prefixes hv
    have hs := stack_from_view s (stack ++ [(byte, child) :: siblings]) (congrArg Frontier.stack hv)
    simp only [List.map_append, List.map_cons, List.map_nil] at hs
    have hcap : s.stack.val.length < Usize.max := by simpa [hs] using stackFits
    obtain ⟨t, stem, step, value, stemView, pref, st⟩ :=
      next_descend s prefixes _ byte child siblings hn hp hs stemFits prefixesFit hcap
    have hstem : stem = Slice.from (byte :: child.prefix.val) (by simpa using stemFits) :=
      Slice.ext _ _ (by simpa using stemView)
    have eq : view t = ⟨prefixes ++ [Slice.from (byte :: child.prefix.val) (by simpa using stemFits)],
        child.value, stack ++ [siblings, child.edges.entries]⟩ := by
      simp [view, value, pref, st, hstem, List.map_map, Function.comp_def]
    exact nextSpec_replace step (ih t eq)

def initialFrontier (t : Tree V) : Frontier V := ⟨[t.prefix], t.value, [t.edges.entries]⟩

/-- Starting the actual consuming iterator exposes exactly the root frontier. -/
theorem intoIter_initial (t : Tree V) : ∃ s, intoIter t = ok s ∧ view s = initialFrontier t := by
  obtain ⟨s, h, p, v, e⟩ := intoIter_spec t
  exact ⟨s, h, by simp [view, initialFrontier, p, v, e]⟩

/-- Actual repeated calls emit exactly this stream and remain exhausted thereafter. -/
inductive Walk {V : Type} : State V → List (Entry V) → Prop where
  | exhausted (s t : State V) : next s = ok (none, t) → next t = ok (none, t) → Walk s []
  | item (s t : State V) (key : Stem) (value : V) (tail : List (Entry V)) :
      next s = ok (some (key, value), t) → Walk t tail → Walk s ((key.val, value) :: tail)

theorem walk_visits (s : State V) (out : List (Entry V)) (visits : Visits (view s) out) :
    Walk s out := by
  induction out generalizing s with
  | nil =>
    obtain ⟨t, h, ht⟩ := next_visits visits s rfl
    exact .exhausted s t h ht
  | cons entry tail ih =>
    rcases entry with ⟨key, value⟩
    obtain ⟨bytes', t, h, hkey, rest⟩ := next_visits visits s rfl
    rw [← hkey]
    exact .item s t bytes' value tail h (ih t rest)

/-- End to end: the actual `into_iter` followed by the actual repeated `next`
    enumerates the ordered DFS stream specified for the root. -/
theorem intoIter_walk (t : Tree V) (out : List (Entry V))
    (visits : Visits (initialFrontier t) out) :
    ∃ s, intoIter t = ok s ∧ Walk s out := by
  obtain ⟨s, h, viewEq⟩ := intoIter_initial t
  exact ⟨s, h, walk_visits s out (viewEq ▸ visits)⟩

private theorem small_bound : 10 ≤ Usize.max := by
  rcases Usize.bounds_eq with h | h
  · rw [h]; simp [U32.max, U32.numBits]
  · rw [h]; simp [U64.max, U64.numBits]

private def stem (xs : List U8) (h : xs.length ≤ Usize.max := by have := small_bound; simp <;> omega) : Stem := Slice.from xs h

private def leaf (xs : Stem) (v : Option Nat) : Tree Nat := .mk xs v ⟨[]⟩
private def child2 : Tree Nat := leaf (stem [7#u8]) (some 20)
private def child3 : Tree Nat := leaf (stem []) none
private def child4 : Tree Nat := leaf (stem []) (some 30)

/-- The witness uses all four frontier rules and checks that consumed siblings do not reappear. -/
private def sample : Tree Nat := .mk (stem []) (some 10) ⟨[
  (2#u8, child2), (3#u8, child3), (4#u8, child4)]⟩

private def sampleEntries : List (Entry Nat) := [([], 10), ([2#u8, 7#u8], 20), ([4#u8], 30)]

private theorem sample_visits : Visits (initialFrontier sample) sampleEntries := by
  have h := small_bound
  change Visits ⟨[stem []], some 10, [[(2#u8, child2), (3#u8, child3), (4#u8, child4)]]⟩ sampleEntries
  apply Visits.emit (keyFits := by simp [stem, bytes])
  refine Visits.descend _ [] 2#u8 child2 _ _ (by simp [child2, leaf, stem]; omega) (by simp; omega) (by simp; omega) ?_
  apply Visits.emit (keyFits := by simp [child2, leaf, stem, bytes]; omega)
  refine Visits.pop _ _ [[(3#u8, child3), (4#u8, child4)]] _ ?_
  refine Visits.descend _ [] 3#u8 child3 _ _ (by simp [child3, leaf, stem]; omega) (by simp; omega) (by simp; omega) ?_
  refine Visits.pop _ _ [[(4#u8, child4)]] _ ?_
  refine Visits.descend _ [] 4#u8 child4 _ _ (by simp [child4, leaf, stem]; omega) (by simp; omega) (by simp; omega) ?_
  apply Visits.emit (keyFits := by simp [child4, leaf, stem, bytes]; omega)
  refine Visits.pop _ _ [[]] _ ?_
  refine Visits.pop [] _ [] _ ?_
  exact Visits.exhausted []

/-- Concrete control for ordered iteration and exhaustion, through the same
    translated constructor and `next` used by the parametric refinement. -/
theorem sample_walk : ∃ s, intoIter sample = ok s ∧ Walk s sampleEntries :=
  intoIter_walk sample sampleEntries sample_visits

open Lean Elab Command in
run_cmd do
  for decl in [``intoIter_spec, ``next_exhausted, ``next_value, ``next_pop,
      ``next_descend, ``next_visits, ``intoIter_walk, ``sample_walk] do
    for axiomName in ← liftCoreM (collectAxioms decl) do
      unless [``propext, ``Classical.choice, ``Quot.sound].contains axiomName do
        throwError "unexpected axiom in {decl}: {axiomName}"

end Mononoke.PrefixTreeIteration
