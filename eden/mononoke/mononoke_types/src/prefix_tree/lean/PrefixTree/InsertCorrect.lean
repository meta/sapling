/-
Copyright (c) Meta Platforms, Inc. and affiliates.

This software may be used and distributed according to the terms of the
GNU General Public License version 2.
-/
import PrefixTree.Prelude
import PrefixTree.NodeView
import PrefixTree.PrefixCount
import PrefixTree.ChildMap
import PrefixTree.CommonPrefixCorrect

namespace Mononoke.PrefixTreeMutation.Pinned
open Aeneas Aeneas.Std Result
open Mononoke.PrefixTreeProof
open AllocModels
open CoreModels
open SmallvecModels
open _root_.alloc.collections.btree.map
open mononoke_types mononoke_types.prefix_tree
open scoped CoreModels


def view : NodeView U8 (Tree V) V where
  stem := fun tree => tree.prefix.val
  value := TreeOps.value
  child := fun tree byte => PinnedMap.find tree.edges byte

abbrev lookup (tree : Tree V) : Lookup U8 V := view.lookup tree

/-- `tree` holds at least one key. -/
def HasKey (tree : Tree V) : Prop := ∃ q v, lookup tree q = some v

/-- The shape that `Default`, `clear` and insertion keep. Child keys strictly increase, as in a
    real `BTreeMap`; every child holds a key; and a tree that holds no key has no stem, value or
    children. A tree built by assigning the public fields need not have it. -/
inductive WellFormed : Tree V → Prop
  | mk (stem : Slice U8) (value : Option V) (m : ChildMap V)
      (sorted : OrderedEntries.Sorted m.entries)
      (keyed : ∀ edge ∈ m.entries, HasKey edge.2)
      (children : ∀ edge ∈ m.entries, WellFormed edge.2)
      (vacant : ¬ HasKey (Tree.mk stem value m) →
        stem.val = [] ∧ value = none ∧ m.entries = []) :
      WellFormed (Tree.mk stem value m)

theorem WellFormed.parts {stem : Slice U8} {value : Option V} {m : ChildMap V}
    (wf : WellFormed (Tree.mk stem value m)) :
    OrderedEntries.Sorted m.entries ∧ (∀ edge ∈ m.entries, HasKey edge.2) ∧
      (∀ edge ∈ m.entries, WellFormed edge.2) ∧
      (¬ HasKey (Tree.mk stem value m) → stem.val = [] ∧ value = none ∧ m.entries = []) := by
  cases wf with
  | mk _ _ _ sorted keyed children vacant => exact ⟨sorted, keyed, children, vacant⟩

/-- A terminating, successful default is required even when overwriting an existing
    key: Rust evaluates the `Default::default()` argument to `get_or_insert` eagerly.
    The caller's `AsRef` must return the byte slice being inserted. -/
def GetOrInsertContract (d : core.default.Default V) (a : core.convert.AsRef K (Slice U8))
    (tree : Tree V) (key : K) (bytes : Slice U8) (default : V) : Prop :=
  ∃ current back, tree.get_or_insert_default d a key = ok (current, back) ∧
    BorrowSpec (lookup tree) bytes.val default current (fun value => lookup (back value)) ∧
    (WellFormed tree → ∀ value, WellFormed (back value))

def InsertContract (d : core.default.Default V) (a : core.convert.AsRef K (Slice U8))
    (tree : Tree V) (key : K) (bytes : Slice U8) (value : V) : Prop :=
  ∃ after, tree.insert d a key value = ok after ∧
    (∀ q, lookup after q = setValue (lookup tree) bytes.val value q) ∧
    (WellFormed tree → WellFormed after)

/-- Composition against the generated `insert`, not an independent insertion routine. -/
theorem insert_of_borrow (d : core.default.Default V) (a : core.convert.AsRef K (Slice U8))
    (tree : Tree V) (key : K) (bytes : Slice U8) (default value : V)
    (h : GetOrInsertContract d a tree key bytes default) : InsertContract d a tree key bytes value := by
  obtain ⟨current, back, forward, spec, wellFormed⟩ := h
  refine ⟨back value, ?_, spec.2 value, fun hwf => wellFormed hwf value⟩
  simp [TreeOps.insert, forward]

private theorem view_with_edges (stem : Slice U8) (value : Option V) (edges : ChildMap V) :
    lookup (Tree.mk stem value edges) =
      node stem.val value (fun b rest => (PinnedMap.find edges b).bind (fun c => lookup c rest)) :=
  NodeView.lookup_as_node view _

@[simp] theorem lookup_nil (stem : Slice U8) (value : Option V) :
    lookup (Tree.mk stem value ⟨[]⟩) = node stem.val value noEdges := by
  rw [view_with_edges]
  rfl

/-- A key written through the returned borrow is held. -/
theorem hasKey_of_spec {before : Lookup U8 V} {key : List U8} {d current : V} {back : V → Tree V}
    (spec : BorrowSpec before key d current (fun v => lookup (back v))) (w : V) : HasKey (back w) :=
  ⟨key, w, by simpa [setValue] using spec.2 w key⟩

theorem wellFormed_of_hasKey {stem : Slice U8} {value : Option V} {m : ChildMap V}
    (sorted : OrderedEntries.Sorted m.entries)
    (keyed : ∀ edge ∈ m.entries, HasKey edge.2) (children : ∀ edge ∈ m.entries, WellFormed edge.2)
    (hk : HasKey (Tree.mk stem value m)) :
    WellFormed (Tree.mk stem value m) :=
  .mk stem value m sorted keyed children (fun h => absurd hk h)

private theorem wellFormed_leaf (stem : Slice U8) (v : V) :
    WellFormed (Tree.mk stem (some v) (⟨[]⟩ : ChildMap V)) ∧
      HasKey (Tree.mk stem (some v) (⟨[]⟩ : ChildMap V)) := by
  have hk : HasKey (Tree.mk stem (some v) (⟨[]⟩ : ChildMap V)) :=
    ⟨stem.val, v, by simp [node]⟩
  exact ⟨wellFormed_of_hasKey (by simp [OrderedEntries.Sorted]) (by simp) (by simp) hk, hk⟩

/-- The keys below a node do not depend on its stem. -/
theorem hasKey_restem {stem stem' : Slice U8} {value : Option V} {m : ChildMap V}
    (h : HasKey (Tree.mk stem value m)) :
    HasKey (Tree.mk stem' value m) := by
  obtain ⟨q, v, hq⟩ := h
  rw [view_with_edges] at hq
  unfold node at hq
  cases hs : strip stem.val q with
  | none => simp [hs] at hq
  | some rest =>
    rw [hs] at hq
    refine ⟨stem'.val ++ rest, v, ?_⟩
    rw [view_with_edges]
    unfold node
    rw [(strip_eq_some_iff stem'.val (stem'.val ++ rest) rest).mpr rfl]
    exact hq

/-- Replacing or adding one child keeps a child map sorted, keyed and well formed. -/
private theorem put_children {m : ChildMap V} {b : U8} {child : Tree V}
    (sorted : OrderedEntries.Sorted m.entries)
    (keyed : ∀ edge ∈ m.entries, HasKey edge.2) (children : ∀ edge ∈ m.entries, WellFormed edge.2)
    (hk : HasKey child) (hwf : WellFormed child) :
    OrderedEntries.Sorted (PinnedMap.put m b child).entries ∧
      (∀ edge ∈ (PinnedMap.put m b child).entries, HasKey edge.2) ∧
      (∀ edge ∈ (PinnedMap.put m b child).entries, WellFormed edge.2) := by
  refine ⟨OrderedEntries.put_sorted CoreModels.compare_u8_lt_trans
    CoreModels.compare_u8_lt_of_gt sorted b child, fun edge he => ?_, fun edge he => ?_⟩
  · rcases OrderedEntries.mem_put he with rfl | he
    · exact hk
    · exact keyed edge he
  · rcases OrderedEntries.mem_put he with rfl | he
    · exact hwf
    · exact children edge he

private theorem empty_children (V : Type) :
    OrderedEntries.Sorted (⟨[]⟩ : ChildMap V).entries ∧
      (∀ edge ∈ (⟨[]⟩ : ChildMap V).entries, HasKey edge.2) ∧
      (∀ edge ∈ (⟨[]⟩ : ChildMap V).entries, WellFormed edge.2) := by
  simp [OrderedEntries.Sorted]

/-- Actual generated empty path: no LCP or edge mutation is involved. -/
private theorem borrow_empty_generated (d : core.default.Default V) (a : core.convert.AsRef K (Slice U8))
    (oldStem bytes : Slice U8) (key : K) (default : V)
    (ha : a.as_ref key = ok bytes) (hd : d.default = ok default) :
    GetOrInsertContract d a (Tree.mk oldStem none ⟨[]⟩) key bytes default := by
  have spec : BorrowSpec (lookup (Tree.mk oldStem none (⟨[]⟩ : ChildMap V))) bytes.val
      default default (fun v => lookup (Tree.mk bytes (some v) (⟨[]⟩ : ChildMap V))) := by
    simp only [lookup_nil]
    exact borrow_empty oldStem.val bytes.val default
  refine ⟨default, fun v => Tree.mk bytes (some v) ⟨[]⟩, ?_, spec,
    fun _ w => (wellFormed_leaf bytes w).1⟩
  rw [PrefixTree.get_or_insert_default.eq_def]
  simp [TreeOps.is_empty, BTreeMap.is_empty,
    Slice.Insts.SmallvecToSmallVec.to_smallvec, Box.Insts.CoreDefaultDefault.default,
    RustOption.get_or_insert, ha, hd]

private theorem index_head (s : Slice U8) (i : Usize) (p tail : List U8) (b : U8)
    (hs : s.val = p ++ b :: tail) (hi : i.val = p.length) : s.index_usize i = ok b := by
  have hidx : s.val[i.val]? = some b := by rw [hs, hi, List.getElem?_append_right (by rfl)]; simp
  simp [Slice.index_usize, Slice.getElem?_Usize_eq, hidx]

private theorem index_end (s : Slice U8) (i : Usize) (p tail : List U8)
    (hs : s.val = p ++ tail) (hi : i.val = p.length) :
    core.slice.index.SliceIndexRangeToUsizeSlice.index ⟨i⟩ s =
      ok (Slice.from p (by have h := s.property; rw [hs] at h; simp at h; omega)) := by
  have hle : i.val ≤ s.val.length := by simp [hi, hs]
  simp [core.slice.index.SliceIndexRangeToUsizeSlice.index, Slice.length, hle]
  apply Slice.ext
  simp [hs, hi]

private theorem index_start (s : Slice U8) (i : Usize) (p suffix : List U8)
    (hs : s.val = p ++ suffix) (hi : i.val = p.length) :
    core.slice.index.SliceIndexRangeFromUsizeSlice.index ⟨i⟩ s =
      ok (Slice.from suffix (by have h := s.property; rw [hs] at h; simp at h; omega)) := by
  have hle : i.val ≤ s.val.length := by simp [hi, hs]
  simp [core.slice.index.SliceIndexRangeFromUsizeSlice.index, Slice.length, hle]
  apply Slice.ext
  simp [Slice.drop, hs, hi]

private theorem clone_u8_copy (xs : List U8) : xs.mapM (liftFun1 core.clone.impls.CloneU8.clone) = ok xs := by
  induction xs with
  | nil => rfl
  | cons b xs ih =>
    simp [List.mapM_cons, core.clone.impls.CloneU8.clone, ih, liftFun1, Bind.bind, Pure.pure]

private theorem from_u8_copy {A : Type} (inst : smallvec.Array A U8) (s : Slice U8) :
    SmallVec.from inst core.clone.CloneU8 s = ok s := by
  simp [SmallVec.from, clone_u8_copy]

private theorem is_empty_cases (s : Slice U8) (v : Option V) (m : ChildMap V) :
    (Tree.mk s v m).is_empty = ok (v.isNone && m.entries.isEmpty) := by
  cases v <;> simp [TreeOps.is_empty, BTreeMap.is_empty,
    core.option.Option.is_none]

private def emptyTree (V : Type) : Tree V := Tree.mk (Slice.from [] (by simp)) none ⟨[]⟩

private theorem emptyTree_is_default (V : Type) :
    (treeDefault V).default = ok (emptyTree V) := by
  simp [TreeOps.default, emptyTree,
    SmallVec.default, RustOption.default,
    BTreeMapKVGlobal.Insts.CoreDefaultDefault.default,
    BTreeMapKVGlobal.new]

private theorem emptyTree_wellFormed (V : Type) : WellFormed (emptyTree V) := by
  unfold emptyTree
  exact .mk _ _ _ (empty_children V).1 (empty_children V).2.1 (empty_children V).2.2
    (fun _ => ⟨rfl, rfl, rfl⟩)

/-- A well-formed tree that `is_empty` calls non-empty holds a key. -/
theorem hasKey_of_not_empty {stem : Slice U8} {value : Option V} {m : ChildMap V}
    (wf : WellFormed (Tree.mk stem value m))
    (hNotEmpty : (Tree.mk stem value m).is_empty = ok false) :
    HasKey (Tree.mk stem value m) := by
  obtain ⟨sorted, keyed, _, _⟩ := wf.parts
  rw [is_empty_cases] at hNotEmpty
  cases value with
  | some v => exact ⟨stem.val, v, by rw [view_with_edges]; simp [node]⟩
  | none =>
    cases hm : m.entries with
    | nil => simp [hm] at hNotEmpty
    | cons edge rest =>
      obtain ⟨b, child⟩ := edge
      have hmem : (b, child) ∈ m.entries := by simp [hm]
      obtain ⟨q, v, hq⟩ := keyed _ hmem
      refine ⟨stem.val ++ b :: q, v, ?_⟩
      rw [view_with_edges]
      simp [node, PinnedMap.find, OrderedEntries.search_of_mem sorted hmem, hq]

/-- The node that a split moves below its new parent keeps the old value and children. -/
private theorem wellFormed_moved {stem rest : Slice U8} {value : Option V} {m : ChildMap V}
    (wf : WellFormed (Tree.mk stem value m))
    (hNotEmpty : (Tree.mk stem value m).is_empty = ok false) :
    WellFormed (Tree.mk rest value m) ∧ HasKey (Tree.mk rest value m) := by
  have hk : HasKey (Tree.mk rest value m) := hasKey_restem (hasKey_of_not_empty wf hNotEmpty)
  obtain ⟨sorted, keyed, children, _⟩ := wf.parts
  exact ⟨wellFormed_of_hasKey sorted keyed children hk, hk⟩

private theorem edge_writeback (m : ChildMap V) (b : U8) (child : Tree V) :
    (fun q tail => (PinnedMap.find (PinnedMap.put m b child) q).bind (fun c => lookup c tail)) =
    setEdge (fun q tail => (PinnedMap.find m q).bind (fun c => lookup c tail)) b (lookup child) := by
  funext q tail
  by_cases h : q = b <;> simp [PinnedMap.find_put, setEdge, h]

private theorem edge_borrow (stem : Slice U8) (rootVal : Option V) (m : ChildMap V)
    (b : U8) (suffix : List U8) (default current : V) (write : V → Tree V)
    (hchild : BorrowSpec ((fun tail => (PinnedMap.find m b).bind (fun c => lookup c tail)) : Lookup U8 V)
      suffix default current (fun v => lookup (write v))) :
    BorrowSpec (lookup (Tree.mk stem rootVal m)) (stem.val ++ b :: suffix)
      default current (fun v => lookup (Tree.mk stem rootVal (PinnedMap.put m b (write v)))) := by
  simp only [view_with_edges, edge_writeback]
  exact borrow_through_edge stem.val rootVal _ b suffix default current _ hchild

private theorem edges_empty (V : Type) :
    (fun q tail => (PinnedMap.find (⟨[]⟩ : ChildMap V) q).bind (fun c => lookup c tail)) = noEdges := by
  rfl

private theorem model_same (stem : Slice U8) (v : Option V) (m : ChildMap V) (d : V) :
    BorrowSpec (lookup (Tree.mk stem v m)) stem.val d (v.getD d)
      (fun w => lookup (Tree.mk stem (some w) m)) := by
  simp only [view_with_edges]
  exact borrow_same_stem stem.val v _ d

private theorem model_short (stem common tail : Slice U8) (b : U8) (v : Option V)
    (m : ChildMap V) (d : V) (hs : stem.val = common.val ++ b :: tail.val) :
    BorrowSpec (lookup (Tree.mk stem v m)) common.val d d
      (fun w => lookup (Tree.mk common (some w)
        (PinnedMap.put ⟨[]⟩ b (Tree.mk tail v m)))) := by
  change BorrowSpec (lookup (Tree.mk stem v m)) common.val d d
    (fun w => lookup (Tree.mk common (some w)
      (PinnedMap.put (⟨[]⟩ : ChildMap V) b (Tree.mk tail v m))))
  simp only [view_with_edges, edge_writeback, edges_empty, hs]
  exact borrow_strict_prefix common.val b tail.val v _ d

private theorem model_diverge (stem common oldTail newTail : Slice U8) (oldByte newByte : U8)
    (v : Option V) (m : ChildMap V) (d : V) (different : newByte ≠ oldByte)
    (hs : stem.val = common.val ++ oldByte :: oldTail.val) :
    BorrowSpec (lookup (Tree.mk stem v m)) (common.val ++ newByte :: newTail.val) d d
      (fun w => lookup (Tree.mk common none
        (PinnedMap.put (PinnedMap.put ⟨[]⟩ oldByte (Tree.mk oldTail v m)) newByte
          (Tree.mk newTail (some w) ⟨[]⟩)))) := by
  simp only [view_with_edges, edge_writeback, edges_empty, hs]
  exact borrow_divergence common.val oldByte newByte oldTail.val newTail.val different v _ d

private theorem default_borrow (d : core.default.Default V) (a : core.convert.AsRef K (Slice U8))
    (stem bytes : Slice U8) (value : Option V) (m : ChildMap V) (key : K) (default : V)
    (ha : a.as_ref key = ok bytes) (hd : d.default = ok default)
    (hNotEmpty : (Tree.mk stem value m).is_empty = ok false)
    (common : Slice U8) (hc : prefix_tree.common_prefix stem bytes = ok common)
    (hs : stem.val = common.val) (hk : bytes.val = common.val) :
    GetOrInsertContract d a (.mk stem value m) key bytes default := by
  have hstem : stem = common := Slice.ext _ _ hs
  have hkey : bytes = common := Slice.ext _ _ hk
  have hn : ¬ common.val.length < stem.val.length := by simp [hs]
  have he : common.len = bytes.len := congrArg Slice.len hkey.symm
  have spec : BorrowSpec (lookup (Tree.mk stem value m)) bytes.val default
      (value.getD default) (fun v => lookup (Tree.mk stem (some v) m)) := by
    rw [hstem, hkey]
    exact model_same common value m default
  refine ⟨value.getD default, fun v => .mk stem (some v) m, ?_, spec, fun wf w => ?_⟩
  · rw [PrefixTree.get_or_insert_default.eq_def]
    simp [hNotEmpty, ha, hc, hd, hn, he, from_u8_copy, SmallVec.len,
      SmallVec.deref, core.convert.IntoFrom.into,
      Box.Insts.CoreDefaultDefault.default, RustOption.get_or_insert]
  · obtain ⟨sorted, keyed, children, _⟩ := wf.parts
    exact wellFormed_of_hasKey sorted keyed children (hasKey_of_spec spec w)

private theorem borrow_short_generated (d : core.default.Default V) (a : core.convert.AsRef K (Slice U8))
    (stem bytes common : Slice U8) (value : Option V) (m : ChildMap V) (key : K) (default : V)
    (ha : a.as_ref key = ok bytes) (hd : d.default = ok default)
    (hNotEmpty : (Tree.mk stem value m).is_empty = ok false)
    (hc : prefix_tree.common_prefix stem bytes = ok common)
    (b : U8) (tail : List U8) (hs : stem.val = common.val ++ b :: tail)
    (hk : bytes.val = common.val) :
    GetOrInsertContract d a (.mk stem value m) key bytes default := by
  have hi : common.len.val = common.val.length := Slice.len_val _
  have hh : common.val.length < stem.val.length := by simp [hs]
  have he : bytes.len = common.len := by apply UScalar.eq_of_val_eq; simp [hk]
  have hj : (common.len.wrapping_add 1#usize).val = (common.val ++ [b]).length := by
    have hmax := stem.property
    rw [hs] at hmax
    simp at hmax
    rw [wrap_succ _ (by rw [hi]; omega), hi]
    simp
  have hsplit : stem.val = (common.val ++ [b]) ++ tail := by simpa using hs
  have htail : tail.length ≤ Usize.max := by have hb := stem.property; rw [hs] at hb; simp at hb; omega
  let t := Slice.from tail htail
  have hNext := index_head stem common.len common.val tail b hs hi
  have hTail : core.slice.index.SliceIndexRangeFromUsizeSlice.index ⟨common.len.wrapping_add 1#usize⟩ stem = ok t :=
    index_start stem _ _ _ hsplit hj
  have hCommon : core.slice.index.SliceIndexRangeToUsizeSlice.index ⟨common.len⟩ stem = ok common := by
    simpa using index_end stem common.len common.val (b :: tail) hs hi
  obtain ⟨old, hm⟩ := PinnedMap.insert_view (⟨[]⟩ : ChildMap V) b (.mk t value m)
  have spec : BorrowSpec (lookup (Tree.mk stem value m)) bytes.val default default
      (fun w => lookup (Tree.mk common (some w) (PinnedMap.put ⟨[]⟩ b (.mk t value m)))) := by
    rw [hk]
    exact model_short stem common t b value m default (by simpa [t] using hs)
  refine ⟨default, fun w => .mk common (some w) (PinnedMap.put ⟨[]⟩ b (.mk t value m)), ?_, spec,
    fun wf w => ?_⟩
  · rw [PrefixTree.get_or_insert_default.eq_def]
    simp [hNotEmpty, ha, hc, from_u8_copy, SmallVec.len, hh,
      SmallVec.deref, core.convert.IntoFrom.into,
      SmallVec.index,
      BTreeMapKVGlobal.new, Slice.Insts.SmallvecToSmallVec.to_smallvec,
      core.option.Option.take, core.mem.take, BTreeMapKVGlobal.Insts.CoreDefaultDefault.default,
      Box.Insts.CoreDefaultDefault.default, hd, RustOption.get_or_insert, lift]
    rw [he]
    have hm' := hm
    simp only [PinnedMap.insert] at hm'
    simp [hNext, hTail, hCommon, hm']
  · obtain ⟨moved, movedKey⟩ := wellFormed_moved (rest := t) wf hNotEmpty
    obtain ⟨sorted, keyed, children⟩ := put_children (b := b) (empty_children V).1 (empty_children V).2.1
      (empty_children V).2.2 movedKey moved
    exact wellFormed_of_hasKey sorted keyed children (hasKey_of_spec spec w)

set_option linter.unusedTactic false in
set_option linter.unreachableTactic false in
private theorem borrow_diverge_generated (d : core.default.Default V) (a : core.convert.AsRef K (Slice U8))
    (stem bytes common : Slice U8) (value : Option V) (m : ChildMap V) (key : K) (default : V)
    (ha : a.as_ref key = ok bytes) (hd : d.default = ok default)
    (hNotEmpty : (Tree.mk stem value m).is_empty = ok false)
    (hc : prefix_tree.common_prefix stem bytes = ok common)
    (oldByte newByte : U8) (oldRest newRest : List U8) (different : newByte ≠ oldByte)
    (hs : stem.val = common.val ++ oldByte :: oldRest)
    (hk : bytes.val = common.val ++ newByte :: newRest) :
    GetOrInsertContract d a (.mk stem value m) key bytes default := by
  have hi : common.len.val = common.val.length := Slice.len_val _
  have hh : common.val.length < stem.val.length := by simp [hs]
  have he : common.len ≠ bytes.len := by
    intro e
    have hlen := congrArg UScalar.val e
    simp [hk] at hlen
  have hj : (common.len.wrapping_add 1#usize).val = common.val.length + 1 := by
    have hmax := stem.property
    rw [hs] at hmax
    simp at hmax
    rw [wrap_succ _ (by rw [hi]; omega), hi]
  have hOldBound : oldRest.length ≤ Usize.max := by have hb := stem.property; rw [hs] at hb; simp at hb; omega
  have hNewBound : newRest.length ≤ Usize.max := by have hb := bytes.property; rw [hk] at hb; simp at hb; omega
  let oldTail := Slice.from oldRest hOldBound
  let newTail := Slice.from newRest hNewBound
  let oldChild : Tree V := .mk oldTail value m
  let newChild : Tree V := .mk newTail none ⟨[]⟩
  let m₁ : ChildMap V := PinnedMap.put ⟨[]⟩ oldByte oldChild
  let m₂ := PinnedMap.put m₁ newByte newChild
  have hOldHead := index_head stem common.len common.val oldRest oldByte hs hi
  have hNewHead := index_head bytes common.len common.val newRest newByte hk hi
  have hOldTail : core.slice.index.SliceIndexRangeFromUsizeSlice.index ⟨common.len.wrapping_add 1#usize⟩ stem = ok oldTail :=
    index_start stem _ (common.val ++ [oldByte]) oldRest (by simpa using hs) (by simpa using hj)
  have hNewTail : core.slice.index.SliceIndexRangeFromUsizeSlice.index ⟨common.len.wrapping_add 1#usize⟩ bytes = ok newTail :=
    index_start bytes _ (common.val ++ [newByte]) newRest (by simpa using hk) (by simpa using hj)
  have hCommon : core.slice.index.SliceIndexRangeToUsizeSlice.index ⟨common.len⟩ stem = ok common := by
    simpa using index_end stem common.len common.val (oldByte :: oldRest) hs hi
  obtain ⟨prev₁, hm₁⟩ := PinnedMap.insert_view (⟨[]⟩ : ChildMap V) oldByte oldChild
  obtain ⟨prev₂, hm₂⟩ := PinnedMap.insert_view m₁ newByte newChild
  have hFresh : PinnedMap.find m₂ newByte = some newChild := by simp [m₂]
  obtain ⟨back, hGet, hBack⟩ := PinnedMap.getMut_lookup m₂ newByte
  rw [hFresh] at hGet
  have hWrite (w : V) : back (some (.mk newTail (some w) ⟨[]⟩)) =
      PinnedMap.put m₁ newByte (.mk newTail (some w) ⟨[]⟩) := by
    rw [hBack newChild hFresh]
    exact PinnedMap.put_twice m₁ newByte newChild _
  have spec : BorrowSpec (lookup (Tree.mk stem value m)) bytes.val default default
      (fun w => lookup (Tree.mk common none
        (PinnedMap.put m₁ newByte (.mk newTail (some w) ⟨[]⟩)))) := by
    rw [hk]
    simpa [newTail, m₁, oldChild] using
      model_diverge stem common oldTail newTail oldByte newByte value m default different (by simpa [oldTail] using hs)
  refine ⟨default, fun w => .mk common none (PinnedMap.put m₁ newByte (.mk newTail (some w) ⟨[]⟩)), ?_, spec,
    fun wf w => ?_⟩
  · rw [PrefixTree.get_or_insert_default.eq_def]
    simp [hNotEmpty, ha, hc, from_u8_copy, SmallVec.len, hh, he,
      SmallVec.deref, core.convert.IntoFrom.into,
      SmallVec.index, hOldHead, hNewHead, hOldTail, hNewTail, hCommon,
      BTreeMapKVGlobal.new, Slice.Insts.SmallvecToSmallVec.to_smallvec,
      core.option.Option.take, core.mem.take, BTreeMapKVGlobal.Insts.CoreDefaultDefault.default,
      hm₁, hm₂, Box.Insts.CoreDefaultDefault.default, hd, RustOption.get_or_insert,
      lift, oldChild, newChild, m₁]
    simp only [Aeneas.Std.core.option.Option.unwrap.mut]
    simp only [PinnedMap.getMut, m₂, m₁, oldChild, newChild] at hGet
    simp [hGet, hWrite, m₁, oldChild]
  · obtain ⟨moved, movedKey⟩ := wellFormed_moved (rest := oldTail) wf hNotEmpty
    obtain ⟨sorted₁, keyed₁, children₁⟩ := put_children (b := oldByte) (empty_children V).1
      (empty_children V).2.1 (empty_children V).2.2 movedKey moved
    obtain ⟨leaf, leafKey⟩ := wellFormed_leaf newTail w
    obtain ⟨sorted, keyed, children⟩ := put_children (m := m₁) (b := newByte) sorted₁ keyed₁ children₁ leafKey leaf
    exact wellFormed_of_hasKey sorted keyed children (hasKey_of_spec spec w)

private theorem borrow_descend_generated (d : core.default.Default V) (a : core.convert.AsRef K (Slice U8))
    (stem bytes common : Slice U8) (value : Option V) (m : ChildMap V) (key : K) (default : V)
    (ha : a.as_ref key = ok bytes)
    (hNotEmpty : (Tree.mk stem value m).is_empty = ok false)
    (hc : prefix_tree.common_prefix stem bytes = ok common)
    (b : U8) (rest : List U8) (hs : stem.val = common.val)
    (hk : bytes.val = common.val ++ b :: rest)
    (ih : ∀ (t : Tree V) (s : Slice U8), s.val.length < bytes.val.length →
      GetOrInsertContract d (Shared0T.Insts.CoreConvertAsRef (Slice.Insts.CoreConvertAsRefSlice U8))
        t s s default) :
    GetOrInsertContract d a (.mk stem value m) key bytes default := by
  have hi : common.len.val = common.val.length := Slice.len_val _
  have hh : ¬ common.val.length < stem.val.length := by simp [hs]
  have he : common.len ≠ bytes.len := by
    intro e
    have hlen := congrArg UScalar.val e
    simp [hk] at hlen
  have hj : (common.len.wrapping_add 1#usize).val = (common.val ++ [b]).length := by
    have hmax := bytes.property
    rw [hk] at hmax
    simp at hmax
    rw [wrap_succ _ (by rw [hi]; omega), hi]
    simp
  have hb : rest.length ≤ Usize.max := by have h := bytes.property; rw [hk] at h; simp at h; omega
  let tail := Slice.from rest hb
  let child := (PinnedMap.find m b).getD (emptyTree V)
  have hTail : core.slice.index.SliceIndexRangeFromUsizeSlice.index ⟨common.len.wrapping_add 1#usize⟩ bytes = ok tail :=
    index_start bytes _ (common.val ++ [b]) rest (by simpa using hk) hj
  have hHead := index_head bytes common.len common.val rest b hk hi
  have hSmall : tail.val.length < bytes.val.length := by simp [tail, hk]; omega
  obtain ⟨c, write, hRec, hSpec, hChild⟩ := ih child tail hSmall
  have spec : BorrowSpec (lookup (Tree.mk stem value m)) bytes.val default c
      (fun w => lookup (Tree.mk stem value (PinnedMap.put m b (write w)))) := by
    have hBefore : lookup child = (fun q => (PinnedMap.find m b).bind (fun c => lookup c q)) := by
      cases h : PinnedMap.find m b with
      | none =>
        have hc' : child = emptyTree V := by simp [child, h]
        rw [hc', emptyTree, lookup_nil]
        funext q
        simp
      | some v => simp [child, h]
    have hChildSpec := hSpec
    rw [hBefore] at hChildSpec
    have hKey : bytes.val = stem.val ++ b :: rest := by simpa [hs] using hk
    rw [hKey]
    exact edge_borrow stem value m b rest default c write (by simpa [tail] using hChildSpec)
  refine ⟨c, fun w => .mk stem value (PinnedMap.put m b (write w)), ?_, spec, fun wf w => ?_⟩
  · rw [PrefixTree.get_or_insert_default.eq_def]
    simp [hNotEmpty, ha, hc, from_u8_copy, SmallVec.len, hh, he,
      SmallVec.deref, core.convert.IntoFrom.into, hHead, hTail, lift]
    obtain ⟨entry, eback, heq, hdef, hwrite⟩ :=
      PinnedMap.mapEntry_view m.entries b _ (emptyTree V) (emptyTree_is_default V)
    have hMap : BTreeMap.entry allocatorClone OrdU8 m b =
        ok (entry, fun updated => ⟨eback updated⟩) := by
      simp [BTreeMap.entry, heq]
    simp [hMap, hdef, ← show child = (PinnedMap.find m b).getD (emptyTree V) from rfl, hRec, hwrite]
  · obtain ⟨sorted, keyed, children, _⟩ := wf.parts
    have childWf : WellFormed child := by
      cases h : PinnedMap.find m b with
      | none => simpa [child, h] using emptyTree_wellFormed V
      | some found => simpa [child, h] using children _ (OrderedEntries.search_mem h)
    obtain ⟨sorted', keyed', children'⟩ := put_children (b := b) sorted keyed children
      (hasKey_of_spec hSpec w) (hChild childWf w)
    exact wellFormed_of_hasKey sorted' keyed' children' (hasKey_of_spec spec w)

theorem get_or_insert_default_correct (d : core.default.Default V) (a : core.convert.AsRef K (Slice U8))
    (tree : Tree V) (key : K) (bytes : Slice U8) (default : V)
    (ha : a.as_ref key = ok bytes) (hd : d.default = ok default) :
    GetOrInsertContract d a tree key bytes default := by
  cases tree with
  | mk stem value m =>
    by_cases isEmpty : value.isNone && m.entries.isEmpty = true
    · cases value with
      | some v => simp at isEmpty
      | none =>
        cases m with
        | mk es =>
          cases es with
          | nil => exact borrow_empty_generated d a stem bytes key default ha hd
          | cons e es => simp at isEmpty
    · have hNotEmpty : (Tree.mk stem value m).is_empty = ok false := by
        rw [is_empty_cases]
        simp_all
      obtain ⟨common, hc, hcVal⟩ := common_prefix_exact stem bytes
      obtain ⟨branch, hBranch⟩ := prefixCount_cases stem.val bytes.val
      rw [← hcVal] at hBranch
      cases branch with
      | same => exact default_borrow d a stem bytes value m key default ha hd hNotEmpty common hc hBranch.1 hBranch.2
      | keyPrefix b tail => exact borrow_short_generated d a stem bytes common value m key default ha hd hNotEmpty hc b tail hBranch.1 hBranch.2
      | diverge oldByte newByte oldTail newTail =>
        exact borrow_diverge_generated d a stem bytes common value m key default ha hd hNotEmpty hc
          oldByte newByte oldTail newTail hBranch.2.2 hBranch.1 hBranch.2.1
      | stemPrefix b suffix =>
        apply borrow_descend_generated d a stem bytes common value m key default ha hNotEmpty hc b suffix hBranch.1 hBranch.2
        intro t s hSmall
        exact get_or_insert_default_correct d
          (Shared0T.Insts.CoreConvertAsRef (Slice.Insts.CoreConvertAsRefSlice U8))
          t s s default (by rfl) hd
termination_by bytes.val.length
decreasing_by exact hSmall

theorem insert_correct (d : core.default.Default V) (a : core.convert.AsRef K (Slice U8))
    (tree : Tree V) (key : K) (bytes : Slice U8) (default value : V)
    (ha : a.as_ref key = ok bytes) (hd : d.default = ok default) :
    InsertContract d a tree key bytes value :=
  insert_of_borrow d a tree key bytes default value (get_or_insert_default_correct d a tree key bytes default ha hd)

open Lean Elab Command in
run_cmd do
  for declaration in [``get_or_insert_default_correct, ``insert_correct] do
    let axioms ← liftCoreM (collectAxioms declaration)
    for axiomName in axioms do
      unless [``propext, ``Classical.choice, ``Quot.sound].contains axiomName do
        throwError "unexpected axiom in {declaration}: {axiomName}"

#print axioms get_or_insert_default_correct
#print axioms insert_correct

end Mononoke.PrefixTreeMutation.Pinned
