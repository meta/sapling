/-
Copyright (c) Meta Platforms, Inc. and affiliates.

This software may be used and distributed according to the terms of the
GNU General Public License version 2.
-/

import Aeneas

namespace Mononoke.ExpansionSpec

open Aeneas.Std (U8)

/-- A node's logical contents, independent of storage and ownership. -/
structure NodeView (V Child : Type) where
  stem : List U8
  value : Option V
  edges : List (U8 × Child)

/-- The value at the empty key and the ordered subtrees below it. -/
abbrev Expansion (V Child : Type) := Option V × List (U8 × NodeView V Child)

/-- Expose exactly one byte, or expose the existing value and children. -/
def expandSpec (view : Child → NodeView V Child) (node : NodeView V Child) :
    Expansion V Child :=
  match node.stem with
  | [] => (node.value, node.edges.map (fun (byte, child) => (byte, view child)))
  | byte :: tail => (none, [(byte, ⟨tail, node.value, node.edges⟩)])

end Mononoke.ExpansionSpec
