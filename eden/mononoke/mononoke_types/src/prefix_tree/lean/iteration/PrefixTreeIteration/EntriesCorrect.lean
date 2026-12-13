/-
Copyright (c) Meta Platforms, Inc. and affiliates.

This software may be used and distributed according to the terms of the
GNU General Public License version 2.
-/
import PrefixTreeIteration.IteratorCorrect
import PrefixTreeIteration.Prelude

namespace Mononoke.PrefixTreeIteration

open Aeneas Aeneas.Std Result mononoke_types
open AllocModels CoreModels SmallvecModels
open Aeneas.Std.alloc.vec
open Aeneas.Std.alloc.collections.btree.map
open scoped CoreModels

/-- Induction over a tree, with a hypothesis for each child. -/
theorem Tree.induction {motive : Tree V → Prop}
    (step : ∀ (stem : Stem) (value : Option V) (entries : List (U8 × Tree V)),
      (∀ edge ∈ entries, motive edge.2) → motive (Tree.mk stem value ⟨entries⟩)) :
    ∀ tree, motive tree
  | ⟨stem, value, ⟨entries⟩⟩ => step stem value entries fun edge _ => Tree.induction step edge.2
termination_by tree => sizeOf tree
decreasing_by
  rename_i h
  rcases edge with ⟨b, c⟩
  have hlt := List.sizeOf_lt_of_mem h
  simp only [Prod.mk.sizeOf_spec] at hlt
  simp only [Tree.mk.sizeOf_spec, BTreeMap.mk.sizeOf_spec]
  omega

set_option linter.unusedVariables false in
/-- The value stored under `key`. This is the definition in `PrefixTree/LookupSpec.lean`, over this
    library's translation of the tree. -/
def lookup (tree : Tree V) (key : List U8) : Option V :=
  if tree.«prefix».val.isPrefixOf key then
    match rest : key.drop tree.«prefix».val.length with
    | [] => tree.value
    | byte :: suffix =>
      match OrderedEntries.search byte tree.edges.entries with
      | none => none
      | some child => lookup child suffix
  else none
termination_by key.length
decreasing_by
  have h := congrArg List.length rest
  simp only [List.length_drop, List.length_cons] at h
  omega

/-- A key is bound when it is the stem and the tree holds a value there, or when it continues past
    the stem through a child that binds the rest. -/
theorem lookup_eq_some_iff (tree : Tree V) (key : List U8) (found : V) :
    lookup tree key = some found ↔
      (key = tree.prefix.val ∧ tree.value = some found) ∨
      ∃ byte rest child, key = tree.prefix.val ++ byte :: rest ∧
        OrderedEntries.search byte tree.edges.entries = some child ∧
        lookup child rest = some found := by
  rw [lookup.eq_def]
  by_cases hPrefix : tree.prefix.val.isPrefixOf key = true
  · obtain ⟨suffix, rfl⟩ := List.isPrefixOf_iff_prefix.mp hPrefix
    rw [ite_eq_left hPrefix]
    have hDrop : (tree.prefix.val ++ suffix).drop tree.prefix.val.length = suffix := List.drop_left
    split
    · rename_i hEq
      rw [hDrop] at hEq
      subst hEq
      simp
    · rename_i byte rest hEq
      rw [hDrop] at hEq
      subst hEq
      constructor
      · intro h
        right
        cases hs : OrderedEntries.search byte tree.edges.entries with
        | none => rw [hs] at h; cases h
        | some child => rw [hs] at h; exact ⟨byte, rest, child, rfl, hs, h⟩
      · rintro (⟨hKey, _⟩ | ⟨b, r, c, hKey, hs, hl⟩)
        · simp at hKey
        · obtain ⟨rfl, rfl⟩ := List.cons.inj (List.append_cancel_left hKey)
          rw [hs]
          exact hl
  · rw [ite_eq_right hPrefix]
    constructor
    · intro h
      cases h
    · rintro (⟨rfl, _⟩ | ⟨b, r, c, rfl, _, _⟩)
      · exact absurd (List.isPrefixOf_iff_prefix.mpr ⟨[], by simp⟩) hPrefix
      · exact absurd (List.isPrefixOf_iff_prefix.mpr ⟨b :: r, rfl⟩) hPrefix

/-- Every child map's keys strictly increase, as in a real `BTreeMap`. -/
inductive SortedTree : Tree V → Prop
  | mk (stem : Stem) (value : Option V) (entries : List (U8 × Tree V))
      (sorted : OrderedEntries.Sorted entries)
      (children : ∀ edge ∈ entries, SortedTree edge.2) :
      SortedTree (Tree.mk stem value ⟨entries⟩)

theorem SortedTree.parts {stem : Stem} {value : Option V} {entries : List (U8 × Tree V)}
    (h : SortedTree (Tree.mk stem value ⟨entries⟩)) :
    OrderedEntries.Sorted entries ∧ ∀ edge ∈ entries, SortedTree edge.2 := by
  cases h with
  | mk _ _ _ sorted children => exact ⟨sorted, children⟩

/-- The entries of `tree` in depth-first order, each key preceded by `pre`. -/
def entriesFrom (pre : List U8) : Tree V → List (Entry V)
  | ⟨stem, value, ⟨edges⟩⟩ =>
    (value.map fun v => (pre ++ stem.val, v)).toList ++
      edges.attach.flatMap fun edge => entriesFrom (pre ++ stem.val ++ [edge.1.1]) edge.1.2
termination_by tree => sizeOf tree
decreasing_by
  obtain ⟨⟨b, c⟩, h⟩ := edge
  have hlt := List.sizeOf_lt_of_mem h
  simp only [Prod.mk.sizeOf_spec] at hlt
  simp only [Tree.mk.sizeOf_spec, BTreeMap.mk.sizeOf_spec]
  omega

private theorem flatMap_attach_val {α β : Type _} (l : List α) (f : α → List β) :
    (l.attach.flatMap fun x => f x.1) = l.flatMap f := by
  induction l with
  | nil => rfl
  | cons a l ih => simp [List.attach_cons, List.flatMap_cons, List.flatMap_map, ih]

theorem entriesFrom_mk (pre : List U8) (stem : Stem) (value : Option V) (edges : List (U8 × Tree V)) :
    entriesFrom pre (Tree.mk stem value ⟨edges⟩) =
      (value.map fun v => (pre ++ stem.val, v)).toList ++
        edges.flatMap fun edge => entriesFrom (pre ++ stem.val ++ [edge.1]) edge.2 := by
  rw [entriesFrom]
  congr 1
  exact flatMap_attach_val edges (fun edge => entriesFrom (pre ++ stem.val ++ [edge.1]) edge.2)

/-- Every key that `entriesFrom` gives extends `pre` and the stem. -/
theorem entriesFrom_key (tree : Tree V) :
    ∀ pre, ∀ entry ∈ entriesFrom pre tree, ∃ rest, entry.1 = pre ++ tree.prefix.val ++ rest := by
  induction tree using Tree.induction with
  | step stem value edges ih =>
    intro pre entry hEntry
    rw [entriesFrom_mk, List.mem_append, List.mem_flatMap] at hEntry
    rcases hEntry with hOwn | ⟨⟨byte, child⟩, hEdge, hChild⟩
    · cases value with
      | none => simp at hOwn
      | some v =>
        simp only [Option.map_some, Option.toList_some, List.mem_singleton] at hOwn
        exact ⟨[], by simp [hOwn, TreeFields.prefix]⟩
    · obtain ⟨rest, hRest⟩ := ih (byte, child) hEdge _ entry hChild
      exact ⟨byte :: (child.prefix.val ++ rest), by simp [hRest, TreeFields.prefix]⟩

/-- On a tree with sorted child maps, `entriesFrom pre` gives exactly the bindings of the tree,
    with `pre` before each key. -/
theorem mem_entriesFrom {tree : Tree V} (sorted : SortedTree tree) :
    ∀ pre key found, (key, found) ∈ entriesFrom pre tree ↔
      ∃ rest, key = pre ++ rest ∧ lookup tree rest = some found := by
  induction tree using Tree.induction with
  | step stem value edges ih =>
    obtain ⟨sortedEdges, sortedChildren⟩ := sorted.parts
    intro pre key found
    rw [entriesFrom_mk, List.mem_append, List.mem_flatMap]
    constructor
    · rintro (hOwn | ⟨⟨byte, child⟩, hEdge, hChild⟩)
      · cases value with
        | none => simp at hOwn
        | some v =>
          simp only [Option.map_some, Option.toList_some, List.mem_singleton, Prod.mk.injEq] at hOwn
          obtain ⟨rfl, rfl⟩ := hOwn
          refine ⟨stem.val, rfl, (lookup_eq_some_iff _ _ _).mpr (Or.inl ⟨rfl, rfl⟩)⟩
      · obtain ⟨rest, hKey, hFound⟩ := (ih (byte, child) hEdge (sortedChildren _ hEdge) _ key found).mp hChild
        refine ⟨stem.val ++ byte :: rest, by simp [hKey], (lookup_eq_some_iff _ _ _).mpr (Or.inr ?_)⟩
        exact ⟨byte, rest, child, rfl, OrderedEntries.search_of_mem sortedEdges hEdge, hFound⟩
    · rintro ⟨rest, rfl, hFound⟩
      rcases (lookup_eq_some_iff _ _ _).mp hFound with ⟨hRest, hValue⟩ | ⟨byte, r, child, hRest, hSearch, hChild⟩
      · left
        simp only [TreeFields.prefix, TreeFields.value] at hRest hValue
        subst hRest hValue
        simp
      · right
        simp only [TreeFields.prefix, TreeFields.edges] at hRest hSearch
        have hEdge := OrderedEntries.search_mem hSearch
        refine ⟨(byte, child), hEdge, (ih (byte, child) hEdge (sortedChildren _ hEdge) _ _ found).mpr ⟨r, ?_, hChild⟩⟩
        simp [hRest]

/-- Byte strings in lexicographic order, with a proper prefix first. -/
abbrev KeyLt (a b : List U8) : Prop := List.Lex (fun x y : U8 => x.val < y.val) a b

private theorem keyLt_append_left (p : List U8) {a b : List U8} (h : KeyLt a b) :
    KeyLt (p ++ a) (p ++ b) := by
  induction p with
  | nil => simpa using h
  | cons x p ih => exact List.Lex.cons ih

private theorem keyLt_extend (p : List U8) (x : U8) (r : List U8) : KeyLt p (p ++ x :: r) := by
  induction p with
  | nil => exact List.Lex.nil
  | cons y p ih => exact List.Lex.cons ih

/-- On a tree with sorted child maps, `entriesFrom` gives its keys in increasing order. -/
theorem entriesFrom_sorted {tree : Tree V} (sorted : SortedTree tree) :
    ∀ pre, (entriesFrom pre tree).Pairwise (fun a b => KeyLt a.1 b.1) := by
  induction tree using Tree.induction with
  | step stem value edges ih =>
    obtain ⟨sortedEdges, sortedChildren⟩ := sorted.parts
    intro pre
    rw [entriesFrom_mk, List.pairwise_append, List.pairwise_flatMap]
    refine ⟨by cases value <;> simp, ⟨fun edge hEdge => ih edge hEdge (sortedChildren edge hEdge) _, ?_⟩, ?_⟩
    · refine List.Pairwise.imp (fun {e₁ e₂} hlt x hx y hy => ?_) sortedEdges
      obtain ⟨r₁, hr₁⟩ := entriesFrom_key _ _ x hx
      obtain ⟨r₂, hr₂⟩ := entriesFrom_key _ _ y hy
      have hByte : e₁.1.val < e₂.1.val := by
        change compare e₁.1.val e₂.1.val = .lt at hlt
        exact compare_lt_iff_lt.mp hlt
      rw [hr₁, hr₂]
      simp only [List.append_assoc, List.cons_append]
      exact keyLt_append_left _ (keyLt_append_left _ (List.Lex.rel hByte))
    · intro x hx y hy
      cases value with
      | none => simp at hx
      | some v =>
        simp only [Option.map_some, Option.toList_some, List.mem_singleton] at hx
        subst hx
        obtain ⟨edge, _, hy⟩ := List.mem_flatMap.mp hy
        obtain ⟨r, hr⟩ := entriesFrom_key _ _ y hy
        rw [hr]
        simp only [List.append_assoc, List.cons_append]
        exact keyLt_append_left _ (keyLt_extend _ _ _)

/-- The entries below the frames of a stack, listed from the top together with their prefixes.
    The children in the top frame extend the key that all the prefixes spell. -/
def framesPending : List Stem → List (List (U8 × Tree V)) → List (Entry V)
  | _, [] => []
  | prefixes, frame :: frames =>
    frame.flatMap (fun edge => entriesFrom (bytes prefixes.reverse ++ [edge.1]) edge.2) ++
      framesPending prefixes.tail frames

/-- What a traversal frontier has yet to emit: the pending value, then the remaining children of
    each frame from the top of the stack down. -/
def pending (f : Frontier V) : List (Entry V) :=
  (f.value.map fun v => (bytes f.prefixes, v)).toList ++ framesPending f.prefixes.reverse f.stack.reverse

private theorem pending_descend (prefixes : List Stem) (stack : List (List (U8 × Tree V))) (byte : U8)
    (child : Tree V) (siblings : List (U8 × Tree V)) (segment : Stem)
    (hSegment : segment.val = byte :: child.prefix.val) :
    pending ⟨prefixes ++ [segment], child.value, stack ++ [siblings, child.edges.entries]⟩ =
      pending ⟨prefixes, none, stack ++ [(byte, child) :: siblings]⟩ := by
  obtain ⟨stem, value, ⟨entries⟩⟩ := child
  simp only [TreeFields.prefix, TreeFields.value,
    TreeFields.edges] at hSegment ⊢
  simp only [pending, framesPending, List.reverse_append, List.reverse_cons, List.reverse_nil,
    List.nil_append, List.cons_append, List.tail_cons, List.reverse_reverse, List.flatMap_cons,
    entriesFrom_mk, bytes, List.flatMap_append, List.flatMap_nil, List.append_nil, Option.map_none,
    Option.toList_none, hSegment, List.append_assoc]

/-- The keys and depths of `tree` fit in `usize`, as they do for a tree in memory. `keyLen` bytes
    come before its stem, and it is `depth` edges below the root. -/
inductive Fits : Nat → Nat → Tree V → Prop
  | mk (keyLen depth : Nat) (stem : Stem) (value : Option V) (entries : List (U8 × Tree V))
      (key : keyLen + stem.val.length ≤ Usize.max)
      (deep : depth + 2 < Usize.max)
      (children : ∀ edge ∈ entries, Fits (keyLen + stem.val.length + 1) (depth + 1) edge.2) :
      Fits keyLen depth (Tree.mk stem value ⟨entries⟩)

theorem Fits.parts {keyLen depth : Nat} {stem : Stem} {value : Option V} {entries : List (U8 × Tree V)}
    (h : Fits keyLen depth (Tree.mk stem value ⟨entries⟩)) :
    keyLen + stem.val.length ≤ Usize.max ∧ depth + 2 < Usize.max ∧
      ∀ edge ∈ entries, Fits (keyLen + stem.val.length + 1) (depth + 1) edge.2 := by
  cases h with
  | mk _ _ _ _ _ key deep children => exact ⟨key, deep, children⟩

/-- Every child in a frame fits below the key of the prefixes up to its frame. Frames and
    prefixes are listed from the top of the stack. -/
def FramesFit : List Stem → List (List (U8 × Tree V)) → Prop
  | _, [] => True
  | prefixes, frame :: frames =>
    (∀ edge ∈ frame, Fits ((bytes prefixes.reverse).length + 1) prefixes.length edge.2) ∧
      FramesFit prefixes.tail frames

private noncomputable def frameSize (frame : List (U8 × Tree V)) : Nat := (frame.map fun edge => sizeOf edge.2).sum

private noncomputable def measure (f : Frontier V) : Nat :=
  (if f.value.isSome then 1 else 0) + (f.stack.map frameSize).sum + f.stack.length

private theorem frameSize_lt (entries : List (U8 × Tree V)) : frameSize entries < sizeOf entries := by
  induction entries with
  | nil => simp [frameSize]
  | cons edge rest ih =>
    obtain ⟨b, c⟩ := edge
    simp only [frameSize, List.map_cons, List.sum_cons] at ih ⊢
    simp only [List.cons.sizeOf_spec, Prod.mk.sizeOf_spec]
    omega

private theorem child_size (stem : Stem) (value : Option V) (entries : List (U8 × Tree V)) :
    frameSize entries + 3 < sizeOf (Tree.mk stem value ⟨entries⟩) := by
  have h := frameSize_lt entries
  have hv : 1 ≤ sizeOf value := by cases value <;> simp
  simp only [Tree.mk.sizeOf_spec, BTreeMap.mk.sizeOf_spec]
  omega

/-- From a frontier whose keys and depths fit, the traversal emits exactly what is pending. -/
private theorem visits_pending (f : Frontier V) (aligned : f.prefixes.length = f.stack.length)
    (keyFits : ∀ v, f.value = some v → (bytes f.prefixes).length ≤ Usize.max)
    (framesFit : FramesFit f.prefixes.reverse f.stack.reverse) : Visits f (pending f) := by
  induction hm : measure f using Nat.strong_induction_on generalizing f with
  | _ m ih =>
    obtain ⟨prefixes, value, stack⟩ := f
    cases value with
    | some v =>
      have hNext := ih _ (by rw [← hm]; simp [measure]) ⟨prefixes, none, stack⟩ aligned (by simp) framesFit rfl
      simpa [pending] using Visits.emit prefixes v stack _ (keyFits v rfl) hNext
    | none =>
      rcases List.eq_nil_or_concat stack with rfl | ⟨st, frame, rfl⟩
      · simpa [pending, framesPending] using Visits.exhausted (V := V) prefixes
      · rcases List.eq_nil_or_concat prefixes with rfl | ⟨ps, p, rfl⟩
        · simp at aligned
        · simp only [List.concat_eq_append] at aligned framesFit hm keyFits ⊢
          simp only [List.length_append, List.length_singleton, Nat.add_right_cancel_iff] at aligned
          simp only [List.reverse_append, List.reverse_cons, List.reverse_nil, List.nil_append,
            List.singleton_append, FramesFit, List.tail_cons] at framesFit
          obtain ⟨hTop, hRest⟩ := framesFit
          simp only [List.reverse_reverse, List.length_cons, List.length_reverse] at hTop
          cases frame with
          | nil =>
            have hNext := ih _ (by rw [← hm]; simp [measure, frameSize]) ⟨ps, none, st⟩ aligned (by simp) hRest rfl
            simpa [pending, framesPending] using Visits.pop ps p st _ hNext
          | cons edge siblings =>
            obtain ⟨byte, child⟩ := edge
            obtain ⟨stem, value, ⟨entries⟩⟩ := child
            obtain ⟨hKeyLen, hDeep, hGrand⟩ := (hTop _ List.mem_cons_self).parts
            have stemFits : stem.val.length < Usize.max := by omega
            have prefixesFit : (ps ++ [p]).length < Usize.max := by simp; omega
            have stackFits : st.length + 1 < Usize.max := by omega
            let segment : Stem := Slice.from (byte :: stem.val) (by simpa using stemFits)
            have hSegment : segment.val = byte :: stem.val := by simp [segment]
            have hBytes : (bytes (ps ++ [p] ++ [segment])).length = (bytes (ps ++ [p])).length + 1 + stem.val.length := by
              simp only [bytes, List.flatMap_append, List.flatMap_cons, List.flatMap_nil, List.append_nil,
                List.length_append, hSegment, List.length_cons]
              omega
            rw [← pending_descend (ps ++ [p]) st byte (Tree.mk stem value ⟨entries⟩) siblings segment hSegment]
            refine Visits.descend (ps ++ [p]) st byte (Tree.mk stem value ⟨entries⟩) siblings _
              stemFits prefixesFit stackFits (ih _ ?_ _ ?_ ?_ ?_ rfl)
            · rw [← hm]
              have hSize := child_size stem value entries
              simp only [frameSize] at hSize
              cases value <;>
                simp only [measure, List.map_append, List.map_cons, List.map_nil, List.sum_append,
                  List.sum_cons, List.sum_nil, List.length_append, List.length_cons, List.length_nil,
                  Option.isSome_none, Option.isSome_some, frameSize, TreeFields.value,
                  TreeFields.edges, Bool.false_eq_true, ↓reduceIte] <;>
                omega
            · simp
              omega
            · intro v _
              simp only [TreeFields.prefix] at hBytes ⊢
              rw [hBytes]
              omega
            · simp only [List.reverse_append, List.reverse_cons, List.reverse_nil, List.nil_append,
                List.cons_append, FramesFit, List.tail_cons, List.reverse_reverse,
                List.length_cons, List.length_reverse, TreeFields.edges]
              refine ⟨fun e he => ?_, fun e he => hTop e (List.mem_cons_of_mem _ he), hRest⟩
              convert hGrand e he using 1
              simp only [bytes, List.flatMap_append, List.flatMap_cons, List.flatMap_nil, List.append_nil,
                List.length_append, TreeFields.prefix] at hKeyLen ⊢
              simp
              omega

/-- `into_iter` followed by repeated `next` yields exactly the bindings of the tree, in increasing
    key order, and then stays exhausted. Child maps must be sorted, as in a real `BTreeMap`, and keys
    and depths must fit in `usize`, as they do in memory. -/
theorem into_iter_entries (tree : Tree V) (sorted : SortedTree tree) (fits : Fits 0 0 tree) :
    ∃ s out, intoIter tree = ok s ∧ Walk s out ∧ out.Pairwise (fun a b => KeyLt a.1 b.1) ∧
      ∀ key value, (key, value) ∈ out ↔ lookup tree key = some value := by
  obtain ⟨stem, value, ⟨entries⟩⟩ := tree
  obtain ⟨-, -, hChildren⟩ := fits.parts
  have hPending : pending (initialFrontier (Tree.mk stem value ⟨entries⟩)) =
      entriesFrom [] (Tree.mk stem value ⟨entries⟩) := by
    simp [pending, initialFrontier, framesPending, entriesFrom_mk, bytes, TreeFields.prefix,
      TreeFields.value, TreeFields.edges]
  have hVisits := visits_pending (initialFrontier (Tree.mk stem value ⟨entries⟩))
    (by simp [initialFrontier])
    (fun _ _ => by simp [initialFrontier, bytes, TreeFields.prefix])
    (by
      simp only [initialFrontier, List.reverse_singleton, FramesFit, and_true,
        TreeFields.prefix, TreeFields.edges]
      intro edge hEdge
      simpa [bytes] using hChildren edge hEdge)
  rw [hPending] at hVisits
  obtain ⟨s, hs, hWalk⟩ := intoIter_walk _ _ hVisits
  refine ⟨s, _, hs, hWalk, entriesFrom_sorted sorted [], fun key found => ?_⟩
  rw [mem_entriesFrom sorted]
  simp

open Lean Elab Command in
run_cmd do
  for decl in [``lookup_eq_some_iff, ``mem_entriesFrom, ``entriesFrom_sorted, ``into_iter_entries] do
    for axiomName in ← liftCoreM (collectAxioms decl) do
      unless [``propext, ``Classical.choice, ``Quot.sound].contains axiomName do
        throwError "unexpected axiom in {decl}: {axiomName}"

end Mononoke.PrefixTreeIteration
