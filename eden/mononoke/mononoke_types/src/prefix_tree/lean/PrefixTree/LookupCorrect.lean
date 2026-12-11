/-
Copyright (c) Meta Platforms, Inc. and affiliates.

This software may be used and distributed according to the terms of the
GNU General Public License version 2.
-/

import PrefixTree.Prelude
import PrefixTree.ChildMap
import CoreModels.Slice
import PrefixTree.LookupPath
open Aeneas Aeneas.Std Result ControlFlow
open Mononoke.PrefixTreeProof
open CoreModels
open SmallvecModels
open _root_.alloc.collections.btree.map

namespace Mononoke.PrefixTree

open mononoke_types

private theorem stripPrefixU8 (key stem : Slice U8) :
    RustSlice.strip_prefix (Slice.Insts.CoreSliceSlicePattern U8)
      PartialEqU8 key stem =
    if stem.val.isPrefixOf key.val then
      ok (some (Slice.from (key.val.drop stem.val.length)
        (by have bound := key.property; simp only [List.length_drop]; omega)))
    else ok none := by
  unfold RustSlice.strip_prefix
  apply CoreModels.Slice.stripPrefix_eq
  intro a b
  change ok (decide (a = b)) = ok (a == b)
  apply congrArg ok
  apply Bool.eq_iff_iff.mpr
  simp only [decide_eq_true_eq, beq_iff_eq]

private theorem mapGetU8 (tree : Tree V) (byte : U8) :
    BTreeMap.get allocatorClone
      (core.borrow.Borrow.Blanket U8) OrdU8 OrdU8 tree.edges byte =
    ok (childAt tree.edges.entries byte) := by
  simpa only [childAt] using Mononoke.PrefixTreeMutation.PinnedMap.get_lookup tree.edges byte

private theorem get_body_miss (tree : Tree V) (key : Slice U8)
    (h : tree.«prefix».val.isPrefixOf key.val ≠ true) :
    GetLoop.body tree key = ok (done none) := by
  simp only [GetLoop.body, h, stripPrefixU8, Bool.false_eq_true, ite_false,
    Aeneas.Std.bind_ok, SmallVec.as_ref,
    RustOption.branch,
    RustOption.from_residual,
      core.intrinsics.assume, read_discriminant, decide_true, ite_true]

private theorem get_body_root (tree : Tree V) (key : Slice U8)
    (h : tree.«prefix».val.isPrefixOf key.val = true)
    (hRest : key.val.drop tree.«prefix».val.length = []) :
    GetLoop.body tree key = ok (done tree.value) := by
  unfold GetLoop.body
  simp only [SmallVec.as_ref, stripPrefixU8, h, ite_true,
    Aeneas.Std.bind_ok, RustOption.branch,
    RustSlice.split_first]
  rw [CoreModels.Slice.splitFirst_nil _ (by simpa only [Slice.from_val] using hRest)]
  simp only [Aeneas.Std.bind_ok]
  cases tree.value <;> simp only [core.option.Option.as_deref, Aeneas.Std.bind_ok,
    core.ops.deref.DerefBoxInst, alloc.boxed.Box.deref]

private theorem get_body_edge (tree : Tree V) (key : Slice U8)
    (h : tree.«prefix».val.isPrefixOf key.val = true) (byte : U8) (rest : Slice U8)
    (hRest : key.val.drop tree.«prefix».val.length = byte :: rest.val) :
    GetLoop.body tree key =
      ok (match childAt tree.edges.entries byte with
        | none => done none
        | some child => cont (child, rest)) := by
  unfold GetLoop.body
  simp only [SmallVec.as_ref, stripPrefixU8, h, ite_true,
    Aeneas.Std.bind_ok, RustOption.branch,
    RustSlice.split_first]
  rw [CoreModels.Slice.splitFirst_cons _ byte rest (by simpa only [Slice.from_val] using hRest)]
  simp only [Aeneas.Std.bind_ok, mapGetU8]
  change Aeneas.Std.bind
    (RustOption.branch (childAt tree.edges.entries byte))
    (fun cf => match cf with
      | .Continue child => ok (cont (child, rest))
      | .Break residual => Aeneas.Std.bind
          (RustOption.from_residual V residual)
          (fun value => ok (done value))) = _
  cases childAt tree.edges.entries byte <;>
    simp only [Aeneas.Std.bind_ok, RustOption.branch,
      RustOption.from_residual,
      core.intrinsics.assume, read_discriminant, decide_true, ite_true]

private theorem get_loop_unfold (tree : Tree V) (key : Slice U8) :
    tree.get_loop key = (do
      let step ← GetLoop.body tree key
      match step with
      | done value => ok value
      | cont (child, rest) => child.get_loop rest) := by
  rw [TreeOps.get_loop, loop.eq_def]
  congr 1
  funext flow
  cases flow with
  | done value => rfl
  | cont args => cases args; rfl

private theorem get_loop_correct (tree : Tree V) (key : Slice U8) :
    tree.get_loop key = ok (lookup tree key.val) := by
  by_cases hPrefix : tree.«prefix».val.isPrefixOf key.val = true
  · cases hs : key.val.drop tree.«prefix».val.length with
    | nil =>
      rw [get_loop_unfold, get_body_root tree key hPrefix hs, lookup.eq_def, ite_eq_left hPrefix, hs]
      rw [Aeneas.Std.bind_ok]
    | cons byte rest =>
      have small : rest.length < key.val.length := by
        have h := congrArg List.length hs
        simp only [List.length_drop, List.length_cons] at h
        omega
      let suffix := Slice.from rest (small.le.trans key.property)
      have hSuffix : suffix.val = rest := Slice.from_val _ _
      rw [get_loop_unfold, get_body_edge tree key hPrefix byte suffix (by rw [hSuffix, hs]),
        lookup.eq_def, ite_eq_left hPrefix, hs, Aeneas.Std.bind_ok]
      dsimp only
      cases childAt tree.edges.entries byte with
      | none => rfl
      | some child =>
        simpa only [hSuffix] using get_loop_correct child suffix
  · rw [get_loop_unfold, get_body_miss tree key hPrefix, lookup.eq_def, ite_eq_right hPrefix, Aeneas.Std.bind_ok]
termination_by key.val.length
decreasing_by simpa only [Slice.from_val] using small

/-- The only effect before lookup is the caller's `AsRef` conversion. -/
theorem rust_get_eq (asRef : core.convert.AsRef K (Slice U8)) (tree : Tree V) (input : K) :
    tree.get asRef input = (do
      let key ← asRef.as_ref input
      ok (lookup tree key.val)) := by
  simp only [TreeOps.get, get_loop_correct]

/-- Total lookup after the caller's `AsRef` returns its byte slice. -/
theorem rust_get_refines_lookup (asRef : core.convert.AsRef K (Slice U8))
    (tree : Tree V) (input : K) (key : Slice U8)
    (hKey : asRef.as_ref input = ok key) :
    tree.get asRef input = ok (lookup tree key.val) := by
  rw [rust_get_eq, hKey, Aeneas.Std.bind_ok]

/-- For an actual byte slice, the refinement is unconditional. -/
theorem rust_get_slice_refines_lookup (tree : Tree V) (key : Slice U8) :
    tree.get (K := Slice U8) ⟨fun slice => ok slice⟩ key = ok (lookup tree key.val) :=
  rust_get_refines_lookup _ tree key key rfl

/-- A successful hit returns exactly the value at the end of the compressed path. -/
theorem rust_get_returns_value_iff (asRef : core.convert.AsRef K (Slice U8))
    (tree : Tree V) (input : K) (key : Slice U8) (value : V)
    (hKey : asRef.as_ref input = ok key) :
    tree.get asRef input = ok (some value) ↔ Reaches V tree key.val value := by
  rw [rust_get_refines_lookup asRef tree input key hKey]
  exact ⟨fun h => (lookup_eq_some_iff tree key.val value).mp (Result.ok_injective h),
    fun h => congrArg ok ((lookup_eq_some_iff tree key.val value).mpr h)⟩

/-- A successful miss means no value is reachable by the exact key. -/
theorem rust_get_returns_none_iff (asRef : core.convert.AsRef K (Slice U8))
    (tree : Tree V) (input : K) (key : Slice U8)
    (hKey : asRef.as_ref input = ok key) :
    tree.get asRef input = ok none ↔ ¬∃ value, Reaches V tree key.val value := by
  constructor
  · intro h ⟨value, reaches⟩
    have hit := (rust_get_returns_value_iff asRef tree input key value hKey).mpr reaches
    have bad : (none : Option V) = some value := Result.ok_injective (h.symm.trans hit)
    contradiction
  · intro h
    rw [rust_get_refines_lookup asRef tree input key hKey]
    cases hLookup : lookup tree key.val with
    | none => rfl
    | some value => exact False.elim (h ⟨value, (lookup_eq_some_iff tree key.val value).mp hLookup⟩)

open Lean Elab Command in
run_cmd do
  for decl in [``rust_get_eq, ``rust_get_refines_lookup, ``rust_get_slice_refines_lookup,
      ``rust_get_returns_value_iff, ``rust_get_returns_none_iff] do
    let axioms ← liftCoreM (collectAxioms decl)
    for axiomName in axioms do
      unless [``propext, ``Classical.choice, ``Quot.sound].contains axiomName do
        throwError "{decl} uses unexpected axiom: {axiomName}"

#print axioms rust_get_refines_lookup
#print axioms rust_get_slice_refines_lookup
#print axioms rust_get_returns_value_iff

end Mononoke.PrefixTree
