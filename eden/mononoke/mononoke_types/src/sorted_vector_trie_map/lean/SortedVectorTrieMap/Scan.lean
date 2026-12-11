/-
Copyright (c) Meta Platforms, Inc. and affiliates.

This software may be used and distributed according to the terms of the
GNU General Public License version 2.
-/

import SortedVectorTrieMap.Spec

namespace SortedVectorProof

/-- Half-open absolute coordinates, corresponding to `make_subtrie(start, end)`. -/
structure Span where
  byte : Byte
  start : Nat
  stop : Nat
  deriving DecidableEq, Repr

def spanChild (entries : List (Entry V)) (depth : Nat) (s : Span) : Child V :=
  (s.byte, project (depth + 1) (window entries s.start s.stop))

/-- Source-shaped scan after the first byte has been read: a change flushes the
    pending run before starting the next. End of input flushes exactly once. -/
def scan (current : Byte) (start index : Nat) : List Byte → List Span
  | [] => [⟨current, start, index⟩]
  | byte :: rest =>
      if byte = current then scan current start (index + 1) rest
      else ⟨current, start, index⟩ :: scan byte index (index + 1) rest

/-- This retains the Rust endpoint fast path; it does not find groups by filtering. -/
def spans (start : Nat) (labels : List Byte) : List Span :=
  match labels with
  | [] => []
  | byte :: rest =>
    if rest.isEmpty || labels.getLast? == some byte then
      [⟨byte, start, start + labels.length⟩]
    else scan byte start (start + 1) rest

def relativeSpan (entries : List (Tagged V)) (start : Nat) (s : Span) : Child V :=
  (s.byte, (window entries (s.start - start) (s.stop - start)).map Prod.snd)

private theorem scan_correct {all : List (Tagged V)} {base run index : Nat}
    {byte : Byte} {pending todo : List (Tagged V)}
    (hbase : base ≤ run)
    (hindex : index = run + pending.length)
    (hdrop : all.drop (run - base) = pending ++ todo)
    (hpending : pending ≠ [])
    (hbyte : ∀ e ∈ pending, e.1 = byte)
    (hnext : ∀ e ∈ todo, byte ≤ e.1)
    (hsort : todo.Pairwise (fun a b => a.1 ≤ b.1)) :
    let children := (scan byte run index (todo.map Prod.fst)).map (relativeSpan all base)
    children.flatMap restore = (pending ++ todo).map untag ∧
    children.Pairwise (fun a b => a.1 < b.1) ∧
    (∀ c ∈ children, c.2 ≠ []) ∧
    (∀ c ∈ children, byte ≤ c.1) := by
  induction todo generalizing run index byte pending with
  | nil =>
    have hw : window all (run - base) (index - base) = pending := by
      rw [window, hdrop, List.append_nil, show index - base - (run - base) = pending.length by omega,
        List.take_length]
    have hrestore : restore (byte, pending.map Prod.snd) = pending.map untag := by
      rw [restore, List.map_map]
      exact List.map_congr_left (fun e he => by simp [untag, hbyte e he])
    simp only [List.map_nil, scan, List.map_cons, relativeSpan, hw, List.flatMap_cons,
      List.flatMap_nil, List.append_nil, hrestore]
    exact ⟨trivial, by simp, by simpa using hpending, by simp⟩
  | cons e es ih =>
    obtain ⟨he, hes⟩ := List.pairwise_cons.mp hsort
    have hlabel := hnext e (by simp)
    have hshift : all.drop (index - base) = e :: es := by
      rw [show index - base = run - base + pending.length by omega, ← List.drop_drop, hdrop]
      simp
    simp only [List.map_cons, scan]
    split
    next heq =>
      have hd : all.drop (run - base) = (pending ++ [e]) ++ es := by simpa using hdrop
      have hbp : ∀ x ∈ pending ++ [e], x.1 = byte := by
        intro x hx
        rcases List.mem_append.mp hx with hl | hr
        · exact hbyte x hl
        · simpa using (show x = e from List.mem_singleton.mp hr) ▸ heq
      simpa using ih (run := run) (index := index + 1) (byte := byte)
        (pending := pending ++ [e]) hbase (by simp; omega) hd (by simp) hbp
        (fun x hx => hnext x (List.mem_cons_of_mem _ hx)) hes
    next hne =>
      have hlt : byte < e.1 := lt_of_le_of_ne hlabel (Ne.symm hne)
      have hw : window all (run - base) (index - base) = pending := by
        rw [window, hdrop, show index - base - (run - base) = pending.length by omega,
          List.take_append_of_le_length (le_refl _), List.take_length]
      have hrestore : restore (byte, pending.map Prod.snd) = pending.map untag := by
        rw [restore, List.map_map]
        exact List.map_congr_left (fun e he => by simp [untag, hbyte e he])
      obtain ⟨hrec, hpw, hne', hlo⟩ := ih (run := index) (index := index + 1) (byte := e.1)
        (pending := [e]) (by omega) (by simp) hshift (by simp) (by simp) he hes
      simp only [List.map_cons, relativeSpan, hw, List.flatMap_cons, hrestore,
        List.pairwise_cons]
      refine ⟨?_, ⟨fun c hc => lt_of_lt_of_le hlt (hlo c hc), hpw⟩, ?_, ?_⟩
      · simpa using congrArg (pending.map untag ++ ·) hrec
      · intro c hc
        rcases List.mem_cons.mp hc with rfl | hc
        · simpa using hpending
        · exact hne' c hc
      · intro c hc
        rcases List.mem_cons.mp hc with rfl | hc
        · exact le_rfl
        · exact le_trans hlabel (hlo c hc)

private theorem equalEndpoints {e : Tagged V} {es : List (Tagged V)}
    (hs : (e :: es).Pairwise (fun a b => a.1 ≤ b.1))
    (hend : ((e :: es).map Prod.fst).getLast? = some e.1) :
    ∀ x ∈ e :: es, x.1 = e.1 := by
  have hs' : ((e :: es).map Prod.fst).Pairwise (· ≤ ·) := List.pairwise_map.mpr hs
  have hfirst := (List.pairwise_cons.mp hs).1
  obtain ⟨pre, hpre⟩ := List.getLast?_eq_some_iff.mp hend
  rw [hpre] at hs'
  have hle := (List.pairwise_append.mp hs').2.2
  intro x hx
  have hm := List.mem_map_of_mem (f := Prod.fst) hx
  rw [hpre] at hm
  rcases List.mem_append.mp hm with h | h
  · refine le_antisymm (hle x.1 h e.1 (by simp)) ?_
    rcases List.mem_cons.mp hx with rfl | ht
    · exact le_rfl
    · exact hfirst x ht
  · exact List.mem_singleton.mp h

theorem spans_correct (base : Nat) (entries : List (Tagged V))
    (hs : entries.Pairwise (fun a b => a.1 ≤ b.1)) :
    let children := (spans base (entries.map Prod.fst)).map (relativeSpan entries base)
    children.flatMap restore = entries.map untag ∧
    children.Pairwise (fun a b => a.1 < b.1) ∧
    ∀ c ∈ children, c.2 ≠ [] := by
  cases entries with
  | nil => simp [spans]
  | cons e es =>
    simp only [List.map_cons, spans]
    split
    next h =>
      have hall : ∀ x ∈ e :: es, x.1 = e.1 := by
        simp only [Bool.or_eq_true, List.isEmpty_iff, List.map_eq_nil_iff, beq_iff_eq] at h
        rcases h with h | h
        · subst es
          simp
        · exact equalEndpoints hs h
      have hw : window (e :: es) (base - base) (base + (e.1 :: es.map Prod.fst).length - base) =
          e :: es := by simp [window]
      simp only [List.map_cons, List.map_nil, relativeSpan, hw, List.flatMap_cons,
        List.flatMap_nil, List.append_nil]
      refine ⟨?_, by simp, by simp⟩
      change restore (e.1, (e :: es).map Prod.snd) = (e :: es).map untag
      rw [restore, List.map_map]
      exact List.map_congr_left (fun x hx => by simp [untag, hall x hx])
    next _ =>
      obtain ⟨ha, hb, hc, _⟩ := scan_correct (all := e :: es) (base := base) (run := base)
        (index := base + 1) (pending := [e]) (todo := es) (byte := e.1)
        le_rfl (by simp) (by simp) (by simp) (by simp)
        (List.pairwise_cons.mp hs).1 (List.pairwise_cons.mp hs).2
      exact ⟨ha, hb, hc⟩

/-- Source-shaped scan of the logical range. This is not a theorem about a
    generated Aeneas Rust function; that requires the separate bridge. -/
def scanExpansion (base : Nat) (entries : List (Entry V)) : Expansion V :=
  let (root, rest) := splitRoot entries
  let nonempty := tagged rest
  let start := base + root.toList.length
  (root, (spans start (nonempty.map Prod.fst)).map (relativeSpan nonempty start))

theorem scanExpansion_correct (base : Nat) (entries : List (Entry V))
    (h : entries.Pairwise (fun a b => List.Lex (· < ·) a.1 b.1)) :
    Expands entries (scanExpansion base entries) := by
  obtain ⟨hr, hrec, hs, hne⟩ := splitRoot_correct entries h
  have hmono := tagged_monotone (splitRoot entries).2 hne hs
  obtain ⟨hpart, hasc, hn⟩ := spans_correct (base + (splitRoot entries).1.toList.length)
    (tagged (splitRoot entries).2) hmono
  refine expands_of_reconstruct _ _ hr hasc hn ?_
  unfold scanExpansion
  change rootEntry (splitRoot entries).1 ++ _ = entries
  rw [hpart, untag_tagged _ hne, hrec]

end SortedVectorProof
