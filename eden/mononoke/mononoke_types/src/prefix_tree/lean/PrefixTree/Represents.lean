/-
Copyright (c) Meta Platforms, Inc. and affiliates.

This software may be used and distributed according to the terms of the
GNU General Public License version 2.
-/
import PrefixTree.Prelude
import PrefixTree.LookupCorrect
import PrefixTree.InsertCorrect
import PrefixTree.ExpandCorrect

/-! A `PrefixTree` holds a finite map from byte strings to values, a set of byte strings when the
values are `()`. A tree represents the map that its lookups give. For every tree representing a map
`S`, each operation gives a tree that represents the same operation applied to `S`, and `get`
answers as `S` does. This holds for any tree, including one built by assigning the public fields.
`is_empty` and the children of `expand` describe `S` exactly on `WellFormed` trees, which
`Default`, `clear` and both insertion paths return. -/

namespace Mononoke.PrefixTree

open Aeneas Aeneas.Std Result
open Mononoke.PrefixTreeProof
open AllocModels
open CoreModels
open SmallvecModels
open _root_.alloc.collections.btree.map
open mononoke_types
open scoped CoreModels
open Mononoke.PrefixTreeMutation (Lookup absent setValue)
open Mononoke.PrefixTreeMutation.Pinned (WellFormed HasKey)

/-- The list semantics of a lookup agrees with the node semantics of the mutation proofs. -/
theorem lookup_eq_pinned (tree : Tree V) (query : List U8) :
    lookup tree query = PrefixTreeMutation.Pinned.lookup tree query := by
  change lookup tree query = PrefixTreeMutation.NodeView.lookup PrefixTreeMutation.Pinned.view tree query
  rw [lookup.eq_def, PrefixTreeMutation.NodeView.lookup_as_node]
  simp only [PrefixTreeMutation.Pinned.view, PrefixTreeMutation.NodeView.edgeObservations,
    PrefixTreeMutation.node, childAt, PrefixTreeMutation.PinnedMap.find]
  by_cases hPrefix : tree.prefix.val.isPrefixOf query = true
  · obtain ⟨suffix, hAppend⟩ := List.isPrefixOf_iff_prefix.mp hPrefix
    have hQuery := hAppend.symm
    have hStrip := (PrefixTreeMutation.strip_eq_some_iff _ _ _).mpr hQuery
    have hDrop : query.drop tree.prefix.val.length = suffix := by rw [hQuery, List.drop_left]
    rw [ite_eq_left hPrefix, hStrip, hDrop]
    cases suffix with
    | nil => rfl
    | cons b rest =>
      change (match PrefixTreeMutation.PinnedMap.find tree.edges b with
        | none => none
        | some child => lookup child rest) =
        (PrefixTreeMutation.PinnedMap.find tree.edges b).bind (fun child => PrefixTreeMutation.Pinned.lookup child rest)
      cases PrefixTreeMutation.PinnedMap.find tree.edges b with
      | none => rfl
      | some child => exact lookup_eq_pinned child rest
  · have hStrip : PrefixTreeMutation.strip tree.prefix.val query = none := by
      cases h : PrefixTreeMutation.strip tree.prefix.val query with
      | none => rfl
      | some suffix =>
        exact False.elim (hPrefix (List.isPrefixOf_iff_prefix.mpr
          ⟨suffix, ((PrefixTreeMutation.strip_eq_some_iff _ _ _).mp h).symm⟩))
    rw [ite_eq_right hPrefix, hStrip]
termination_by query.length
decreasing_by rw [hQuery]; simp; omega

/-- `tree` holds exactly the bindings of `S`. -/
def Represents (tree : Tree V) (S : Lookup U8 V) : Prop := ∀ key, lookup tree key = S key

/-- Every tree represents exactly one map. -/
theorem represents_lookup (tree : Tree V) : Represents tree (lookup tree) := fun _ => rfl

theorem Represents.unique {tree : Tree V} {S S' : Lookup U8 V} (h : Represents tree S)
    (h' : Represents tree S') : S = S' :=
  funext fun key => (h key).symm.trans (h' key)

private theorem Represents.pinned {tree : Tree V} {S : Lookup U8 V} (h : Represents tree S) :
    PrefixTreeMutation.Pinned.lookup tree = S :=
  funext fun key => (lookup_eq_pinned tree key).symm.trans (h key)

private theorem represents_of_pinned {tree : Tree V} {S : Lookup U8 V}
    (h : ∀ key, PrefixTreeMutation.Pinned.lookup tree key = S key) : Represents tree S :=
  fun key => (lookup_eq_pinned tree key).trans (h key)

private theorem pinned_node (tree : Tree V) :
    PrefixTreeMutation.Pinned.lookup tree = PrefixTreeMutation.node tree.prefix.val tree.value
      (fun b rest => (PrefixTreeMutation.PinnedMap.find tree.edges b).bind
        (fun child => PrefixTreeMutation.Pinned.lookup child rest)) :=
  PrefixTreeMutation.NodeView.lookup_as_node _ tree

private def vacantTree (V : Type) : Tree V := .mk (Slice.from [] (by simp)) none ⟨[]⟩

private theorem vacant_represents (V : Type) : Represents (vacantTree V) absent :=
  represents_of_pinned fun key =>
    (congrFun (PrefixTreeMutation.Pinned.lookup_nil (Slice.from [] (by simp)) (none : Option V)) key).trans
      (PrefixTreeMutation.node_nil_empty _ _)

private theorem vacant_wellFormed (V : Type) : WellFormed (vacantTree V) := by
  unfold vacantTree
  exact .mk _ _ _ (by simp [OrderedEntries.Sorted]) (by simp) (by simp)
    (fun _ => ⟨by simp, rfl, rfl⟩)

/-- `Default` gives a well-formed tree representing the empty map. -/
theorem default_represents (V : Type) :
    ∃ tree, (treeDefault V).default = ok tree ∧
      Represents tree absent ∧ WellFormed tree :=
  ⟨vacantTree V, by
    simp [TreeOps.default, vacantTree,
      SmallVec.default, RustOption.default,
      BTreeMapKVGlobal.Insts.CoreDefaultDefault.default,
      BTreeMapKVGlobal.new],
    vacant_represents V, vacant_wellFormed V⟩

/-- `clear` gives a well-formed tree representing the empty map. -/
theorem clear_represents (tree : Tree V) :
    ∃ after, tree.clear = ok after ∧ Represents after absent ∧ WellFormed after :=
  ⟨vacantTree V, by
    simp [TreeOps.clear, vacantTree, smallvec.SmallVec.clear,
      BTreeMap.clear],
    vacant_represents V, vacant_wellFormed V⟩

/-- `get` answers as `S` does. -/
theorem get_represents (asRef : core.convert.AsRef K (Slice U8)) {tree : Tree V} {S : Lookup U8 V}
    (h : Represents tree S) (input : K) (key : Slice U8) (hKey : asRef.as_ref input = ok key) :
    tree.get asRef input = ok (S key.val) := by
  rw [rust_get_refines_lookup asRef tree input key hKey, h]

/-- `insert` gives a tree representing `S` with `key` bound to `value`. -/
theorem insert_represents (d : core.default.Default V) (default : V) (hd : d.default = ok default)
    (asRef : core.convert.AsRef K (Slice U8)) {tree : Tree V} {S : Lookup U8 V} (h : Represents tree S)
    (input : K) (key : Slice U8) (hKey : asRef.as_ref input = ok key) (value : V) :
    ∃ after, tree.insert d asRef input value = ok after ∧ Represents after (setValue S key.val value) ∧
      (WellFormed tree → WellFormed after) := by
  obtain ⟨after, hInsert, hAt, hwf⟩ :=
    PrefixTreeMutation.Pinned.insert_correct d asRef tree input key default value hKey hd
  refine ⟨after, hInsert, represents_of_pinned fun q => ?_, hwf⟩
  rw [hAt q, h.pinned]

/-- `get_or_insert_default` returns the value of `key` in `S`, or the default if `key` is absent.
    Writing `value` through the returned borrow gives a tree representing `S` with `key` bound to
    `value`; writing back the returned value models leaving the borrow unchanged. -/
theorem get_or_insert_default_represents (d : core.default.Default V) (default : V)
    (hd : d.default = ok default) (asRef : core.convert.AsRef K (Slice U8)) {tree : Tree V}
    {S : Lookup U8 V} (h : Represents tree S) (input : K) (key : Slice U8)
    (hKey : asRef.as_ref input = ok key) :
    ∃ current writeback, tree.get_or_insert_default d asRef input = ok (current, writeback) ∧
      current = (S key.val).getD default ∧
      (∀ value, Represents (writeback value) (setValue S key.val value)) ∧
      (WellFormed tree → ∀ value, WellFormed (writeback value)) := by
  obtain ⟨current, writeback, hBorrow, spec, hwf⟩ :=
    PrefixTreeMutation.Pinned.get_or_insert_default_correct d asRef tree input key default hKey hd
  refine ⟨current, writeback, hBorrow, by rw [spec.1, h.pinned],
    fun value => represents_of_pinned fun q => ?_, hwf⟩
  rw [← h.pinned]
  exact spec.2 value q

private theorem is_empty_mk (stem : Slice U8) (value : Option V)
    (m : ChildMap V) :
    (Tree.mk stem value m).is_empty = ok (value.isNone && m.entries.isEmpty) := by
  cases value <;> simp [TreeOps.is_empty, BTreeMap.is_empty,
    core.option.Option.is_none]

/-- A `true` from `is_empty` means that `S` is empty, for any tree. -/
theorem is_empty_true {tree : Tree V} {S : Lookup U8 V} (h : Represents tree S)
    (hEmpty : tree.is_empty = ok true) (key : List U8) : S key = none := by
  obtain ⟨stem, value, ⟨entries⟩⟩ := tree
  rw [is_empty_mk] at hEmpty
  cases value with
  | some v => simp at hEmpty
  | none =>
    cases entries with
    | cons e es => simp at hEmpty
    | nil =>
      rw [← h.pinned, PrefixTreeMutation.Pinned.lookup_nil]
      exact PrefixTreeMutation.node_nil_empty _ _

/-- On a well-formed tree, `is_empty` answers whether `S` is empty. A tree built by assigning the
    public fields can hold children without keys, and then `is_empty` answers `false`. -/
theorem is_empty_represents {tree : Tree V} {S : Lookup U8 V} (wf : WellFormed tree)
    (h : Represents tree S) :
    ∃ empty, tree.is_empty = ok empty ∧ (empty = true ↔ ∀ key, S key = none) := by
  obtain ⟨stem, value, m⟩ := tree
  cases hb : (value.isNone && m.entries.isEmpty) with
  | true =>
    have hEmpty : (Tree.mk stem value m).is_empty = ok true := by rw [is_empty_mk, hb]
    exact ⟨true, hEmpty, ⟨fun _ => is_empty_true h hEmpty, fun _ => rfl⟩⟩
  | false =>
    have hNotEmpty : (Tree.mk stem value m).is_empty = ok false := by rw [is_empty_mk, hb]
    refine ⟨false, hNotEmpty, ⟨fun hFalse => absurd hFalse (by simp), fun hNone => ?_⟩⟩
    obtain ⟨q, v, hq⟩ := PrefixTreeMutation.Pinned.hasKey_of_not_empty wf hNotEmpty
    rw [h.pinned, hNone q] at hq
    cases hq

/-- The `AsRef` of a byte slice. -/
def sliceAsRef : core.convert.AsRef (Slice U8) (Slice U8) := Slice.Insts.CoreConvertAsRefSlice U8

/-- The operations that give a new tree. `getOrInsertDefault` leaves the returned borrow
    unchanged, and `overwriteBorrow` writes `value` through it. -/
inductive Edit (V : Type) where
  | insert (key : Slice U8) (value : V)
  | getOrInsertDefault (key : Slice U8)
  | overwriteBorrow (key : Slice U8) (value : V)
  | clear

/-- An operation on a tree. -/
def Edit.run (d : core.default.Default V) (tree : Tree V) : Edit V → Result (Tree V)
  | .insert key value => tree.insert d sliceAsRef key value
  | .getOrInsertDefault key => do
    let (current, writeback) ← tree.get_or_insert_default d sliceAsRef key
    ok (writeback current)
  | .overwriteBorrow key value => do
    let (_, writeback) ← tree.get_or_insert_default d sliceAsRef key
    ok (writeback value)
  | .clear => tree.clear

/-- The same operation on a map. -/
def Edit.onMap (default : V) (S : Lookup U8 V) : Edit V → Lookup U8 V
  | .insert key value | .overwriteBorrow key value => setValue S key.val value
  | .getOrInsertDefault key => setValue S key.val ((S key.val).getD default)
  | .clear => absent

/-- For any tree representing `S`, every operation succeeds and gives a tree representing the same
    operation applied to `S`. It keeps a well-formed tree well formed. -/
theorem Edit.run_represents (d : core.default.Default V) (default : V) (hd : d.default = ok default)
    {tree : Tree V} {S : Lookup U8 V} (h : Represents tree S) (edit : Edit V) :
    ∃ after, edit.run d tree = ok after ∧ Represents after (edit.onMap default S) ∧
      (WellFormed tree → WellFormed after) := by
  cases edit with
  | insert key value => exact insert_represents d default hd sliceAsRef h key key rfl value
  | getOrInsertDefault key =>
    obtain ⟨current, writeback, hBorrow, hCurrent, hRep, hwf⟩ :=
      get_or_insert_default_represents d default hd sliceAsRef h key key rfl
    refine ⟨writeback current, by simp [Edit.run, hBorrow], ?_, fun wf => hwf wf current⟩
    rw [Edit.onMap, ← hCurrent]
    exact hRep current
  | overwriteBorrow key value =>
    obtain ⟨current, writeback, hBorrow, _, hRep, hwf⟩ :=
      get_or_insert_default_represents d default hd sliceAsRef h key key rfl
    exact ⟨writeback value, by simp [Edit.run, hBorrow], hRep value, fun wf => hwf wf value⟩
  | clear =>
    obtain ⟨after, hClear, hRep, hwf⟩ := clear_represents tree
    exact ⟨after, hClear, hRep, fun _ => hwf⟩

/-- The keys of `S` that start with `byte`, without that byte. -/
def below (S : Lookup U8 V) (byte : U8) : Lookup U8 V := fun key => S (byte :: key)

private theorem view_injective {a b : Tree V} (h : ExpansionSpec.view a = ExpansionSpec.view b) :
    a = b := by
  obtain ⟨sa, va, ⟨ea⟩⟩ := a
  obtain ⟨sb, vb, ⟨eb⟩⟩ := b
  simp only [ExpansionSpec.view, ExpansionSpec.NodeView.mk.injEq, TreeOps.prefix,
    TreeOps.value, TreeOps.edges] at h
  obtain ⟨hs, hv, he⟩ := h
  subst hv he
  rw [Slice.ext sa sb hs]

private theorem node_cons (b : U8) (t key : List U8) (value : Option V)
    (edges : PrefixTreeMutation.Edges U8 V) :
    PrefixTreeMutation.node (b :: t) value edges (b :: key) = PrefixTreeMutation.node t value edges key := by
  simp [PrefixTreeMutation.node, PrefixTreeMutation.strip]

private theorem view_mk (stem : Slice U8) (value : Option V) (entries : List (U8 × Tree V)) :
    ExpansionSpec.view (Tree.mk stem value ⟨entries⟩) = ⟨stem.val, value, entries⟩ := rfl

private theorem map_view_injective {xs ys : List (U8 × Tree V)}
    (h : xs.map (fun edge => (edge.1, ExpansionSpec.view edge.2)) =
      ys.map (fun edge => (edge.1, ExpansionSpec.view edge.2))) : xs = ys := by
  induction xs generalizing ys with
  | nil => cases ys with
    | nil => rfl
    | cons y ys => simp at h
  | cons x xs ih =>
    cases ys with
    | nil => simp at h
    | cons y ys =>
      simp only [List.map_cons, List.cons.injEq, Prod.mk.injEq] at h
      obtain ⟨⟨h₁, h₂⟩, h₃⟩ := h
      obtain ⟨x₁, x₂⟩ := x
      obtain ⟨y₁, y₂⟩ := y
      simp only at h₁ h₂
      rw [h₁, view_injective h₂, ih h₃]

private theorem expand_result (tree : Tree V) (hbound : tree.edges.entries.length ≤ Usize.max) :
    ∃ root children, tree.expand = ok (root, children) ∧
      ExpansionSpec.expandSpec ExpansionSpec.view (ExpansionSpec.view tree) =
        (root, children.val.map (fun edge : ExpansionSpec.Edge V => (edge.1, ExpansionSpec.view edge.2))) := by
  have h := ExpansionSpec.baseline_expand_correct tree hbound
  cases hExpand : tree.expand with
  | ret result =>
    obtain ⟨root, children⟩ := result
    simp [hExpand] at h
    exact ⟨root, children, rfl, h.symm⟩
  | vis i k => simp [hExpand] at h
  | div => simp [hExpand] at h

private theorem expand_children (stem : Slice U8) (value : Option V) (entries : List (U8 × Tree V))
    (hbound : entries.length ≤ Usize.max) :
    ∃ root children, (Tree.mk stem value ⟨entries⟩).expand = ok (root, children) ∧
      (stem.val = [] ∧ root = value ∧ children.val = entries ∨
        ∃ b t cs, stem.val = b :: t ∧ cs.val = t ∧ root = none ∧
          children.val = [(b, Tree.mk cs value ⟨entries⟩)]) := by
  obtain ⟨root, children, hExpand, hSpec⟩ := expand_result (Tree.mk stem value ⟨entries⟩) hbound
  refine ⟨root, children, hExpand, ?_⟩
  rw [view_mk] at hSpec
  cases hs : stem.val with
  | nil =>
    simp only [ExpansionSpec.expandSpec, hs] at hSpec
    obtain ⟨hRoot, hMap⟩ := Prod.mk.inj hSpec
    exact Or.inl ⟨rfl, hRoot.symm, (map_view_injective hMap).symm⟩
  | cons b t =>
    simp only [ExpansionSpec.expandSpec, hs] at hSpec
    obtain ⟨hRoot, hMap⟩ := Prod.mk.inj hSpec
    obtain ⟨⟨b', child⟩, hChildren, hChild⟩ := List.map_eq_singleton_iff.mp hMap.symm
    obtain ⟨cs, cv, ⟨ce⟩⟩ := child
    simp only [view_mk, Prod.mk.injEq, ExpansionSpec.NodeView.mk.injEq] at hChild
    obtain ⟨hb, hcs, hv, he⟩ := hChild
    subst hb hv he
    exact Or.inr ⟨_, _, cs, rfl, hcs, hRoot.symm, hChildren⟩

/-- `expand` splits `S` into its value at the empty key and, for every byte, the keys after that
    byte, which the returned children hold as a child map would. This holds for any tree. -/
theorem expand_represents {tree : Tree V} {S : Lookup U8 V} (h : Represents tree S)
    (hbound : tree.edges.entries.length ≤ Usize.max) :
    ∃ root children, tree.expand = ok (root, children) ∧ root = S [] ∧
      ∀ byte key, below S byte key =
        (OrderedEntries.search byte children.val).bind (fun child => lookup child key) := by
  obtain ⟨stem, value, ⟨entries⟩⟩ := tree
  obtain ⟨root, children, hExpand, hShape⟩ := expand_children stem value entries hbound
  refine ⟨root, children, hExpand, ?_⟩
  rcases hShape with ⟨hs, rfl, hChildren⟩ | ⟨b, t, cs, hs, hcs, rfl, hChildren⟩
  · refine ⟨?_, fun byte key => ?_⟩
    · rw [← h.pinned, pinned_node]
      simp [hs, PrefixTreeMutation.node, TreeOps.prefix, TreeOps.value]
    · rw [below, ← h.pinned, pinned_node, hChildren]
      simp [hs, PrefixTreeMutation.node, PrefixTreeMutation.strip, TreeOps.prefix,
        TreeOps.edges, PrefixTreeMutation.PinnedMap.find, lookup_eq_pinned]
  · refine ⟨?_, fun byte key => ?_⟩
    · rw [← h.pinned, pinned_node]
      simp [hs, PrefixTreeMutation.node, PrefixTreeMutation.strip, TreeOps.prefix]
    · rw [below, ← h.pinned, pinned_node, hChildren]
      by_cases hb : b = byte
      · rw [← hb]
        have hSearch : ∀ child : Tree V, OrderedEntries.search b [(b, child)] = some child := by
          intro child
          simp [OrderedEntries.search]
        rw [hSearch, Option.bind_some, lookup_eq_pinned, pinned_node (Tree.mk cs _ _)]
        simp only [TreeOps.prefix, TreeOps.value, TreeOps.edges,
          hs, hcs, node_cons]
      · have hne : compare b byte ≠ .eq := fun e => hb (Std.compare_eq_iff_eq.mp e)
        cases hc : compare b byte with
        | eq => exact absurd hc hne
        | lt => simp [hs, hb, hc, PrefixTreeMutation.node, PrefixTreeMutation.strip, TreeOps.prefix,
            OrderedEntries.search]
        | gt => simp [hs, hb, hc, PrefixTreeMutation.node, PrefixTreeMutation.strip, TreeOps.prefix,
            OrderedEntries.search]

/-- On a well-formed tree, `expand` returns one child for each byte that starts a key of `S`, in
    increasing byte order. Each child is well formed and represents the keys after its byte. -/
theorem expand_exact {tree : Tree V} {S : Lookup U8 V} (wf : WellFormed tree) (h : Represents tree S)
    (hbound : tree.edges.entries.length ≤ Usize.max) :
    ∃ root children, tree.expand = ok (root, children) ∧ root = S [] ∧
      OrderedEntries.Sorted children.val ∧
      (∀ edge ∈ children.val, WellFormed edge.2 ∧ Represents edge.2 (below S edge.1)) ∧
      ∀ byte, (∃ key value, below S byte key = some value) ↔ ∃ child, (byte, child) ∈ children.val := by
  obtain ⟨root, children, hExpand, hRoot, hBelow⟩ := expand_represents h hbound
  have hShape : OrderedEntries.Sorted children.val ∧
      ∀ edge ∈ children.val, WellFormed edge.2 ∧ HasKey edge.2 := by
    obtain ⟨stem, value, ⟨entries⟩⟩ := tree
    obtain ⟨sorted, keyed, kids, vacant⟩ := wf.parts
    obtain ⟨root', children', hExpand', hChildren⟩ := expand_children stem value entries hbound
    rw [hExpand] at hExpand'
    obtain ⟨-, hSame⟩ := Prod.mk.inj (Result.ok_injective hExpand')
    rw [hSame]
    rcases hChildren with ⟨_, _, hChildren⟩ | ⟨b, t, cs, hs, hcs, _, hChildren⟩
    · rw [hChildren]
      exact ⟨sorted, fun edge he => ⟨kids edge he, keyed edge he⟩⟩
    · have hTreeKey : HasKey (Tree.mk stem value ⟨entries⟩) := by
        by_contra hNone
        have hNil := (vacant hNone).1
        rw [hs] at hNil
        cases hNil
      have hKey : HasKey (Tree.mk cs value ⟨entries⟩) :=
        PrefixTreeMutation.Pinned.hasKey_restem hTreeKey
      rw [hChildren]
      refine ⟨by simp [OrderedEntries.Sorted], fun edge he => ?_⟩
      rw [List.mem_singleton] at he
      subst he
      exact ⟨PrefixTreeMutation.Pinned.wellFormed_of_hasKey sorted keyed kids hKey, hKey⟩
  obtain ⟨sorted, hChildren⟩ := hShape
  refine ⟨root, children, hExpand, hRoot, sorted, fun ⟨b, child⟩ hEdge => ⟨(hChildren _ hEdge).1, fun key => ?_⟩,
    fun byte => ⟨fun ⟨key, value, hValue⟩ => ?_, fun ⟨child, hChild⟩ => ?_⟩⟩
  · rw [hBelow, OrderedEntries.search_of_mem sorted hEdge]
    rfl
  · rw [hBelow] at hValue
    cases hSearch : OrderedEntries.search byte children.val with
    | none => rw [hSearch] at hValue; cases hValue
    | some child => exact ⟨child, OrderedEntries.search_mem hSearch⟩
  · obtain ⟨key, value, hValue⟩ := (hChildren _ hChild).2
    refine ⟨key, value, ?_⟩
    rw [hBelow, OrderedEntries.search_of_mem sorted hChild, Option.bind_some, lookup_eq_pinned]
    exact hValue

open Lean Elab Command in
run_cmd do
  for decl in [``lookup_eq_pinned, ``represents_lookup, ``Represents.unique, ``default_represents,
      ``clear_represents, ``get_represents, ``insert_represents, ``get_or_insert_default_represents,
      ``is_empty_true, ``is_empty_represents, ``Edit.run_represents, ``expand_represents, ``expand_exact] do
    for axiomName in ← liftCoreM (collectAxioms decl) do
      unless [``propext, ``Classical.choice, ``Quot.sound].contains axiomName do
        throwError "unexpected axiom in {decl}: {axiomName}"

end Mononoke.PrefixTree
