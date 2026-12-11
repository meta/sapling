/-
Copyright (c) Meta Platforms, Inc. and affiliates.

This software may be used and distributed according to the terms of the
GNU General Public License version 2.
-/
import PrefixTree.Prelude

/-! The `BTreeMap` model's operations on the `u8`-keyed child maps of a `PrefixTree`. -/

namespace Mononoke.PrefixTreeMutation.PinnedMap
open Aeneas Aeneas.Std Result AllocModels CoreModels
open Mononoke.PrefixTreeProof
open _root_.alloc.collections.btree.map
open scoped CoreModels

abbrev Map (V : Type) := BTreeMap U8 V Global
abbrev find (m : Map V) (key : U8) := OrderedEntries.search key m.entries
abbrev put (m : Map V) (key : U8) (value : V) : Map V := ⟨OrderedEntries.put key value m.entries⟩
abbrev getMut (m : Map V) (key : U8) :=
  BTreeMap.get_mut allocatorClone
    ({borrow := core.borrow.Borrow.Blanket.borrow} : core.borrow.Borrow U8 U8)
    OrdU8 OrdU8 m key
abbrev insert (m : Map V) (key : U8) (v : V) :=
  BTreeMap.insert allocatorClone OrdU8 m key v

theorem insert_view (m : Map V) (b : U8) (v : V) :
    ∃ old, insert m b v = ok (old, put m b v) :=
  BTreeMap.insert_put _ OrdU8 cmp_u8 m b v

@[simp] theorem find_put (m : Map V) (b q : U8) (v : V) :
    find (put m b v) q = if q = b then some v else find m q :=
  OrderedEntries.search_put compare_u8_gt_trans m.entries b q v

theorem getMut_lookup (m : Map V) (key : U8) :
    ∃ back, getMut m key = ok (find m key, back) ∧
      ∀ old, find m key = some old → ∀ w, back (some w) = put m key w :=
  BTreeMap.get_mut_search _ _ OrdU8 OrdU8 (fun _ => rfl) cmp_u8
    m key

theorem get_lookup (m : Map V) (key : U8) :
    BTreeMap.get allocatorClone
      (core.borrow.Borrow.Blanket U8) OrdU8 OrdU8 m key =
    ok (find m key) :=
  BTreeMap.get_search _ _ OrdU8 OrdU8 (fun _ => rfl) cmp_u8 m key

theorem mapEntry_view (entries : List (U8 × V)) (key : U8)
    (d : core.default.Default V) (dval : V) (hd : d.default = ok dval) :
    ∃ (e : entry.Entry U8 V Global)
      (back : entry.Entry U8 V Global → List (U8 × V)),
      BTreeMap.mapEntry OrdU8.cmp key entries = ok (e, back) ∧
      entry.Entry.or_default OrdU8 d
          allocatorClone e =
        ok ((OrderedEntries.search key entries).getD dval, fun w => .Occupied ⟨key, w⟩) ∧
      ∀ w, back (.Occupied ⟨key, w⟩) = OrderedEntries.put key w entries :=
  BTreeMap.mapEntry_put allocatorClone _ cmp_u8 OrdU8
    d dval hd key entries

theorem put_twice (m : Map V) (key : U8) (v w : V) : put (put m key v) key w = put m key w := by
  simp only [put, OrderedEntries.put_put]

end Mononoke.PrefixTreeMutation.PinnedMap
