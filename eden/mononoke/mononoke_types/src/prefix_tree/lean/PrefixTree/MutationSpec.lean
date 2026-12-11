/-
Copyright (c) Meta Platforms, Inc. and affiliates.

This software may be used and distributed according to the terms of the
GNU General Public License version 2.
-/
import Lean

/-! Semantic lemmas for the mutation proof. This module intentionally does not define
an insertion algorithm or refer to generated code. The generated writeback closures
must be shown to have the branch observations established here. -/

namespace Mononoke.PrefixTreeMutation

abbrev Key (Byte : Type) := List Byte
abbrev Lookup (Byte V : Type) := Key Byte → Option V
abbrev Edges (Byte V : Type) := Byte → Lookup Byte V

variable {Byte V : Type} [DecidableEq Byte]

/-- Matches the bytes, not just the length. -/
def strip : Key Byte → Key Byte → Option (Key Byte)
  | [], key => some key
  | _ :: _, [] => none
  | p :: ps, q :: qs => if p = q then strip ps qs else none

theorem strip_eq_some_iff (p q rest : Key Byte) :
    strip p q = some rest ↔ q = p ++ rest := by
  induction p generalizing q with
  | nil => simp [strip]
  | cons p ps ih =>
    cases q with
    | nil => simp [strip]
    | cons q qs =>
      by_cases h : p = q
      · subst q; simp [strip, ih]
      · simp [strip, h, Ne.symm h]

theorem strip_append (p s q : Key Byte) :
    strip (p ++ s) q = (strip p q).bind (strip s) := by
  induction p generalizing q with
  | nil => rfl
  | cons p ps ih =>
    cases q with
    | nil => rfl
    | cons q qs => by_cases h : p = q <;> simp [strip, h, ih]

def node (stem : Key Byte) (value : Option V) (edges : Edges Byte V) : Lookup Byte V :=
  fun q => match strip stem q with
    | none => none
    | some [] => value
    | some (b :: rest) => edges b rest

def absent : Lookup Byte V := fun _ => none

def noEdges : Edges Byte V := fun _ => absent

def setEdge (edges : Edges Byte V) (b : Byte) (child : Lookup Byte V) : Edges Byte V :=
  fun c => if c = b then child else edges c

def setValue (before : Lookup Byte V) (key : Key Byte) (value : V) : Lookup Byte V :=
  fun q => if q = key then some value else before q

/-- `current` is the existing value or the default; for any value later assigned through
    the returned borrow, `writeback` changes exactly the lookup at `key`. In particular,
    writing back `current` models an unchanged returned borrow. -/
def BorrowSpec (before : Lookup Byte V) (key : Key Byte) (default current : V)
    (writeback : V → Lookup Byte V) : Prop :=
  current = (before key).getD default ∧
    ∀ replacement q, writeback replacement q = setValue before key replacement q

theorem BorrowSpec.close_unchanged {before : Lookup Byte V} {key : Key Byte} {default current : V}
    {writeback : V → Lookup Byte V} (h : BorrowSpec before key default current writeback)
    (q : Key Byte) :
    writeback current q =
      if q = key then some ((before key).getD default) else before q := by
  rw [h.2, h.1]; rfl

@[simp] theorem node_nil_empty (stem : Key Byte) (q : Key Byte) :
    node stem (none : Option V) noEdges q = none := by
  cases h : strip stem q with
  | none => simp [node, h]
  | some rest => cases rest <;> simp [node, h, noEdges, absent]

@[simp] theorem strip_self (p : Key Byte) : strip p p = some [] :=
  (strip_eq_some_iff p p []).2 (by simp)

@[simp] theorem strip_path (p : Key Byte) (b : Byte) (tail : Key Byte) :
    strip p (p ++ b :: tail) = some (b :: tail) :=
  (strip_eq_some_iff p _ _).2 rfl

/-- Empty-node path: the old physical stem may be arbitrary (`is_empty` ignores it). -/
theorem borrow_empty (oldStem key : Key Byte) (d : V) :
    BorrowSpec (node oldStem none noEdges) key d d (fun v => node key (some v) noEdges) := by
  constructor
  · simp
  · intro v q
    unfold setValue
    rw [node_nil_empty]
    cases h : strip key q with
    | none =>
      have hne : q ≠ key := fun e => by subst q; simp at h
      simp [node, h, hne]
    | some tail =>
      cases tail with
      | nil =>
        have he : q = key := by simpa using (strip_eq_some_iff key q []).1 h
        simp [node, he]
      | cons b rest =>
        have hne : q ≠ key := fun e => by subst q; simp at h
        simp [node, h, hne, noEdges, absent]

/-- Exact match: the returned reference is to the root value. -/
theorem borrow_same_stem (stem : Key Byte) (value : Option V) (edges : Edges Byte V) (d : V) :
    BorrowSpec (node stem value edges) stem d (value.getD d)
      (fun v => node stem (some v) edges) := by
  constructor
  · simp [node]
  · intro v q
    unfold setValue
    by_cases h : q = stem
    · subst q; simp [node]
    · cases hs : strip stem q with
      | none => simp [node, h, hs]
      | some rest =>
        cases rest with
        | nil => exact (h (by simpa using (strip_eq_some_iff stem q []).1 hs)).elim
        | cons b rest => simp [node, h, hs]

/-- Putting the next stem byte on an outgoing edge is observationally neutral. -/
theorem factor_stem (common : Key Byte) (b : Byte) (tail : Key Byte)
    (value : Option V) (edges : Edges Byte V) :
    node (common ++ b :: tail) value edges =
      node common none (setEdge noEdges b (node tail value edges)) := by
  funext q
  rw [show node (common ++ b :: tail) value edges q =
      (match (strip common q).bind (strip (b :: tail)) with
      | none => none | some [] => value | some (c :: more) => edges c more) from by
    unfold node; rw [strip_append]]
  cases hs : strip common q with
  | none => simp [node, hs]
  | some s =>
    cases s with
    | nil => simp [strip, node, hs]
    | cons c more =>
      by_cases e : c = b
      · subst c; simp [node, hs, setEdge, strip]
      · simp [node, hs, setEdge, strip, e, Ne.symm e, noEdges, absent]

/-- Strict-prefix split: the old value and edges move under the old stem byte. -/
theorem borrow_strict_prefix (common : Key Byte) (b : Byte) (tail : Key Byte)
    (value : Option V) (edges : Edges Byte V) (d : V) :
    BorrowSpec (node (common ++ b :: tail) value edges) common d d
      (fun v => node common (some v) (setEdge noEdges b (node tail value edges))) := by
  rw [factor_stem]
  exact borrow_same_stem common none _ d

/-- Change one child under an otherwise intact parent (also covers inserting a vacant edge
    when its default child denotes the same everywhere-absent lookup). -/
theorem borrow_through_edge (stem : Key Byte) (value : Option V) (edges : Edges Byte V)
    (b : Byte) (tail : Key Byte) (d current : V) (writeChild : V → Lookup Byte V)
    (child : BorrowSpec (edges b) tail d current writeChild) :
    BorrowSpec (node stem value edges) (stem ++ b :: tail) d current
      (fun v => node stem value (setEdge edges b (writeChild v))) := by
  constructor
  · simpa [node] using child.1
  · intro v q
    let key := stem ++ b :: tail
    change node stem value (setEdge edges b (writeChild v)) q = setValue (node stem value edges) key v q
    unfold setValue
    cases hs : strip stem q with
    | none =>
      have hn : q ≠ key := fun e => by subst q; simp [key] at hs
      simp [node, hs, hn]
    | some s =>
      cases s with
      | nil =>
        have hn : q ≠ key := fun e => by subst q; simp [key] at hs
        simp [node, hs, hn]
      | cons c more =>
        have he : q = stem ++ c :: more := (strip_eq_some_iff stem q _).1 hs
        by_cases h : c = b
        · subst c
          simpa [node, hs, setEdge, key, he, setValue] using child.2 v more
        · have hn : q ≠ key := by simp [key, he, h]
          simp [node, hs, setEdge, h, hn]

/-- Divergent split: the next two bytes are distinct, so the descendant holding the old
    contents cannot be overwritten by inserting or writing back the fresh sibling. -/
theorem borrow_divergence (common : Key Byte) (oldByte newByte : Byte)
    (oldTail newTail : Key Byte) (different : newByte ≠ oldByte)
    (value : Option V) (edges : Edges Byte V) (d : V) :
    BorrowSpec (node (common ++ oldByte :: oldTail) value edges)
      (common ++ newByte :: newTail) d d
      (fun v => node common none
        (setEdge (setEdge noEdges oldByte (node oldTail value edges)) newByte
          (node newTail (some v) noEdges))) := by
  rw [factor_stem]
  apply borrow_through_edge
  have empty_lookup : node ([] : Key Byte) (none : Option V) noEdges = absent := by
    funext q
    simp [absent]
  simpa [empty_lookup, setEdge, different, noEdges] using
    (borrow_empty ([] : Key Byte) newTail d)

open Lean Elab Command in
run_cmd do
  for declaration in [``borrow_empty, ``borrow_same_stem, ``borrow_strict_prefix,
      ``borrow_divergence, ``borrow_through_edge, ``BorrowSpec.close_unchanged] do
    let axioms ← liftCoreM (collectAxioms declaration)
    for axiomName in axioms do
      unless [``propext, ``Classical.choice, ``Quot.sound].contains axiomName do
        throwError "unexpected axiom in {declaration}: {axiomName}"

end Mononoke.PrefixTreeMutation
