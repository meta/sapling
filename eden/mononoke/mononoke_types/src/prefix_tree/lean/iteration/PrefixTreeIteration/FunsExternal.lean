/-
Copyright (c) Meta Platforms, Inc. and affiliates.

This software may be used and distributed according to the terms of the
GNU General Public License version 2.
-/
module
public import CoreModels
public import PrefixTreeIteration.Types
@[expose] public section

open Aeneas Aeneas.Std Result

namespace mononoke_types

-- Aeneas translates this call on Option<&mut T> with a backward function: the
-- Continue arm carries a mutable borrow, so its eventual value writes back to the
-- Some arm. In the crate's namespace it takes precedence over the by-value model
-- in `CoreModels.Option`.
def core.option.Option.Insts.CoreOpsTry_traitTry.branch {T : Type u} (x : Option T) :
    Result (Aeneas.Std.core.ops.control_flow.ControlFlow (Option Never) T ×
      (Aeneas.Std.core.ops.control_flow.ControlFlow (Option Never) T → Option T)) :=
  match x with
  | none => ok (.Break none, fun _ => none)
  | some value => ok (.Continue value, fun updated =>
      match updated with
      | .Break _ => some value
      | .Continue current => some current)

end mononoke_types
