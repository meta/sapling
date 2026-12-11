/-
Copyright (c) Meta Platforms, Inc. and affiliates.

This software may be used and distributed according to the terms of the
GNU General Public License version 2.
-/

import PrefixTree.Prelude
import PrefixTree.ChildMap
open Aeneas Aeneas.Std
open Mononoke.PrefixTreeProof

namespace Mononoke.PrefixTree


def childAt (edges : List (Edge V)) (byte : U8) : Option (Tree V) :=
  Mononoke.PrefixTreeMutation.PinnedMap.find ⟨edges⟩ byte

-- This is the list semantics of the existing expansion contract.
set_option linter.unusedVariables false in
def lookup (tree : Tree V) (key : List U8) : Option V :=
  if tree.«prefix».val.isPrefixOf key then
    match rest : key.drop tree.«prefix».val.length with
    | [] => tree.value
    | byte :: suffix =>
      match childAt tree.edges.entries byte with
      | none => none
      | some child => lookup child suffix
  else none
termination_by key.length
decreasing_by
  have h := congrArg List.length rest
  simp only [List.length_drop, List.length_cons] at h
  omega

end Mononoke.PrefixTree
