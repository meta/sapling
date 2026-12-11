/-
Copyright (c) Meta Platforms, Inc. and affiliates.

This software may be used and distributed according to the terms of the
GNU General Public License version 2.
-/

import PrefixTree.LookupSpec
open Aeneas Aeneas.Std

namespace Mononoke.PrefixTree

/-- A key reaches a value only after consuming the whole compressed path. -/
inductive Reaches (V : Type) : Tree V → List U8 → V → Prop where
  | here {tree value} : tree.value = some value → Reaches V tree tree.«prefix».val value
  | descend {tree child byte suffix value} :
      childAt tree.edges.entries byte = some child → Reaches V child suffix value →
      Reaches V tree (tree.«prefix».val ++ byte :: suffix) value

theorem lookup_of_reaches (h : Reaches V tree key value) : lookup tree key = some value := by
  induction h with
  | @here tree value hValue =>
    have hPrefix := List.isPrefixOf_iff_prefix.mpr (show tree.«prefix».val <+: tree.«prefix».val from ⟨[], by simp⟩)
    rw [lookup.eq_def, ite_eq_left hPrefix, List.drop_length]
    exact hValue
  | @descend tree child byte suffix value hChild _ ih =>
    have hPrefix := List.isPrefixOf_iff_prefix.mpr (List.prefix_append tree.«prefix».val (byte :: suffix))
    rw [lookup.eq_def, ite_eq_left hPrefix, List.drop_left]
    dsimp only
    rw [hChild]
    exact ih

theorem reaches_of_lookup (tree : Tree V) (key : List U8) (value : V)
    (h : lookup tree key = some value) : Reaches V tree key value := by
  by_cases hPrefix : tree.«prefix».val.isPrefixOf key = true
  · obtain ⟨suffix, hk⟩ := List.isPrefixOf_iff_prefix.mp hPrefix
    have hDrop : key.drop tree.«prefix».val.length = suffix := by rw [← hk, List.drop_left]
    rw [lookup.eq_def, ite_eq_left hPrefix, hDrop] at h
    cases suffix with
    | nil =>
      rw [List.append_nil] at hk
      rw [← hk]
      exact .here h
    | cons byte rest =>
      dsimp only at h
      cases hChild : childAt tree.edges.entries byte with
      | none => rw [hChild] at h; contradiction
      | some child =>
        rw [hChild] at h
        have hSmall : rest.length < key.length := by rw [← hk, List.length_append, List.length_cons]; omega
        have reached := reaches_of_lookup child rest value h
        rw [← hk]
        exact .descend hChild reached
  · rw [lookup.eq_def, ite_eq_right hPrefix] at h
    contradiction
termination_by key.length
decreasing_by exact hSmall

theorem lookup_eq_some_iff (tree : Tree V) (key : List U8) (value : V) :
    lookup tree key = some value ↔ Reaches V tree key value :=
  ⟨reaches_of_lookup tree key value, lookup_of_reaches⟩

end Mononoke.PrefixTree
