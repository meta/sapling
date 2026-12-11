/-
Copyright (c) Meta Platforms, Inc. and affiliates.

This software may be used and distributed according to the terms of the
GNU General Public License version 2.
-/

import Mathlib.Data.List.Sort

/-! Pure observational contract for Mononoke's sorted-vector trie. No Rust
    definitions are imported here; the generated-code bridge is a separate file. -/
namespace SortedVectorProof

abbrev Byte := Fin 256
abbrev Key := List Byte
abbrev Entry (V : Type) := Key × V
abbrev Child (V : Type) := Byte × List (Entry V)
abbrev Expansion (V : Type) := Option V × List (Child V)

/-- Half-open range. Bounds are a separate precondition, not silent truncation. -/
def window (entries : List α) (start stop : Nat) : List α :=
  (entries.drop start).take (stop - start)

def project (depth : Nat) (entries : List (Entry V)) : List (Entry V) :=
  entries.map (fun (key, value) => (key.drop depth, value))

def lookup (name : Key) (entries : List (Entry V)) : Option V :=
  (entries.find? (fun entry => decide (entry.1 = name))).map Prod.snd

def startsWithByte (byte : Byte) (e : Entry V) : Bool := e.1.head? == some byte

def bucket (byte : Byte) (entries : List (Entry V)) : List (Entry V) :=
  (entries.filter (startsWithByte byte)).map (fun (key, value) => (key.drop 1, value))

def restore (child : Child V) : List (Entry V) :=
  child.2.map (fun (key, value) => (child.1 :: key, value))

def rootEntry (value : Option V) : List (Entry V) :=
  value.toList.map (fun v => ([], v))

/-- The view of the *current range*, not the whole backing vector, is the domain.
    `stem.length` is the Rust prefix offset. Neither pointer identity nor a
    refcount occurs in this representation. -/
structure Valid (backing : List (Entry V)) (start stop : Nat) (stem : Key) : Prop where
  start_le_stop : start ≤ stop
  stop_le_length : stop ≤ backing.length
  commonPrefix : ∀ e ∈ window backing start stop, ∃ suffix, e.1 = stem ++ suffix
  sorted : (window backing start stop).Pairwise
    (fun a b => a.1 = b.1 ∨ List.Lex (· < ·) a.1 b.1)
  distinct : ((window backing start stop).map Prod.fst).Nodup

/-- Declarative specification: lookup of the empty suffix, exactly one nonempty
    filter bucket per present first byte, sorted labels, and exact reconstruction.
    `V` is already observational. An actual `Clone` must return successfully and
    preserve the observed value when called on the optional root. -/
structure Expands (entries : List (Entry V)) (out : Expansion V) : Prop where
  root : out.1 = lookup [] entries
  ascending : out.2.Pairwise (fun a b => a.1 < b.1)
  exactBucket : ∀ child ∈ out.2, child.2 ≠ [] ∧ child.2 = bucket child.1 entries
  complete : ∀ byte, bucket byte entries ≠ [] → ∃ child ∈ out.2, child.1 = byte
  reconstruct : rootEntry out.1 ++ out.2.flatMap restore = entries

private theorem lex_cancel_left {xs ys : Key} (stem : Key)
    (h : List.Lex (· < ·) (stem ++ xs) (stem ++ ys)) : List.Lex (· < ·) xs ys := by
  induction stem with
  | nil => exact h
  | cons byte stem ih =>
    cases h with
    | rel hh => exact (lt_irrefl byte hh).elim
    | cons hh => exact ih hh

private theorem drop_stem {key : Key} {stem suffix : Key} (h : key = stem ++ suffix) :
    key.drop stem.length = suffix := by
  subst key
  simp

theorem relative_sorted {backing : List (Entry V)} {start stop : Nat} {stem : Key}
    (h : Valid backing start stop stem) :
    (project stem.length (window backing start stop)).Pairwise
      (fun a b => List.Lex (· < ·) a.1 b.1) := by
  have hd := List.pairwise_map.mp (List.nodup_iff_pairwise_ne.mp h.distinct)
  rw [project, List.pairwise_map, List.pairwise_iff_getElem]
  intro i j hi hj hij
  let entries := window backing start stop
  have hs := List.pairwise_iff_getElem.mp h.sorted i j hi hj hij
  have hne := List.pairwise_iff_getElem.mp hd i j hi hj hij
  obtain ⟨s, hs'⟩ := h.commonPrefix entries[i] (List.getElem_mem hi)
  obtain ⟨t, ht'⟩ := h.commonPrefix entries[j] (List.getElem_mem hj)
  have hlex := hs.resolve_left hne
  change List.Lex (· < ·) (entries[i].1.drop stem.length) (entries[j].1.drop stem.length)
  rw [drop_stem hs', drop_stem ht']
  rw [hs', ht'] at hlex
  exact lex_cancel_left stem hlex

def splitRoot (entries : List (Entry V)) : Option V × List (Entry V) :=
  match entries with
  | ([], value) :: rest => (some value, rest)
  | _ => (none, entries)

private theorem lex_empty_right {k : Key} (h : List.Lex (· < ·) k []) : False := by
  cases h

theorem splitRoot_correct (entries : List (Entry V))
    (h : entries.Pairwise (fun a b => List.Lex (· < ·) a.1 b.1)) :
    (splitRoot entries).1 = lookup [] entries ∧
    rootEntry (splitRoot entries).1 ++ (splitRoot entries).2 = entries ∧
    ((splitRoot entries).2).Pairwise (fun a b => List.Lex (· < ·) a.1 b.1) ∧
    ∀ e ∈ (splitRoot entries).2, e.1 ≠ [] := by
  cases entries with
  | nil => simp [splitRoot, lookup, rootEntry]
  | cons first rest =>
    obtain ⟨key, value⟩ := first
    obtain ⟨hfirst, hrest⟩ := List.pairwise_cons.mp h
    have hne : ∀ e ∈ rest, e.1 ≠ [] := by
      intro e he hn
      have hh := hfirst e he
      rw [hn] at hh
      exact lex_empty_right hh
    cases key with
    | nil => exact ⟨by simp [splitRoot, lookup], rfl, hrest, hne⟩
    | cons byte suffix =>
      have hall : ∀ e ∈ (byte :: suffix, value) :: rest, e.1 ≠ [] := by
        intro e he
        rcases List.mem_cons.mp he with rfl | he
        · simp
        · exact hne e he
      refine ⟨?_, rfl, h, hall⟩
      rw [lookup, List.find?_eq_none.mpr, Option.map_none]
      · rfl
      · intro e he
        simpa using hall e he

/-- An entry after the optional empty key has been removed. -/
abbrev Tagged (V : Type) := Byte × Entry V

def untag (t : Tagged V) : Entry V := (t.1 :: t.2.1, t.2.2)

def tagged (entries : List (Entry V)) : List (Tagged V) :=
  entries.filterMap fun e => e.1.head?.map fun byte => (byte, (e.1.drop 1, e.2))

theorem untag_tagged (entries : List (Entry V)) (h : ∀ e ∈ entries, e.1 ≠ []) :
    (tagged entries).map untag = entries := by
  induction entries with
  | nil => rfl
  | cons e es ih =>
    have htail := ih (fun x hx => h x (List.mem_cons_of_mem _ hx))
    rcases e with ⟨key, v⟩
    cases key with
    | nil => exact (h ([], v) (by simp) rfl).elim
    | cons b k =>
      change (b :: k, v) :: (tagged es).map untag = (b :: k, v) :: es
      rw [htail]

private theorem lex_head_le {a b : Tagged V}
    (h : List.Lex (· < ·) (untag a).1 (untag b).1) : a.1 ≤ b.1 := by
  rcases a with ⟨a, p⟩
  rcases b with ⟨b, q⟩
  cases h with
  | rel h => exact le_of_lt h
  | cons _ => exact le_rfl

theorem tagged_monotone (entries : List (Entry V))
    (hne : ∀ e ∈ entries, e.1 ≠ [])
    (hs : entries.Pairwise (fun a b => List.Lex (· < ·) a.1 b.1)) :
    (tagged entries).Pairwise (fun a b => a.1 ≤ b.1) := by
  rw [← untag_tagged entries hne] at hs
  exact (List.pairwise_map.mp hs).imp lex_head_le

private theorem bucket_root (value : Option V) (entries : List (Entry V)) (byte : Byte) :
    bucket byte (rootEntry value ++ entries) = bucket byte entries := by
  cases value <;> simp [bucket, rootEntry, startsWithByte]

private theorem bucket_restore (byte : Byte) (child : Child V) :
    bucket byte (restore child) = if child.1 = byte then child.2 else [] := by
  rcases child with ⟨label, entries⟩
  induction entries with
  | nil => split <;> rfl
  | cons entry entries ih =>
    rcases entry with ⟨key, value⟩
    change bucket byte ([(label :: key, value)] ++ restore (label, entries)) = _
    have happ : bucket byte ([(label :: key, value)] ++ restore (label, entries)) =
        bucket byte [(label :: key, value)] ++ bucket byte (restore (label, entries)) := by
      simp only [bucket, List.filter_append, List.map_append]
    rw [happ, ih]
    by_cases h : label = byte <;> simp [bucket, startsWithByte, h]

private theorem bucket_append (byte : Byte) (a b : List (Entry V)) :
    bucket byte (a ++ b) = bucket byte a ++ bucket byte b := by
  simp [bucket]

private theorem bucket_absent (children : List (Child V)) (byte : Byte)
    (h : ∀ c ∈ children, c.1 ≠ byte) : bucket byte (children.flatMap restore) = [] := by
  induction children with
  | nil => rfl
  | cons c cs ih =>
    simp [bucket_append, bucket_restore, h c (by simp),
      ih (fun d hd => h d (List.mem_cons_of_mem _ hd))]

private theorem bucket_present (children : List (Child V)) (child : Child V)
    (h : children.Pairwise (fun a b => a.1 < b.1)) (hm : child ∈ children) :
    bucket child.1 (children.flatMap restore) = child.2 := by
  induction children with
  | nil => simp at hm
  | cons head rest ih =>
    obtain ⟨hfirst, htail⟩ := List.pairwise_cons.mp h
    rw [List.flatMap_cons, bucket_append, bucket_restore]
    rcases List.mem_cons.mp hm with rfl | hm
    · simp [bucket_absent rest child.1 (fun c hc => (ne_of_lt (hfirst c hc)).symm)]
    · simp [(ne_of_lt (hfirst child hm)), ih htail hm]

/-- Exact reconstruction plus unique, nonempty children implies the filter spec.
    List equality (not a set equality) rules out both omissions and duplication. -/
theorem expands_of_reconstruct (entries : List (Entry V)) (out : Expansion V)
    (hroot : out.1 = lookup [] entries)
    (hs : out.2.Pairwise (fun a b => a.1 < b.1))
    (hn : ∀ child ∈ out.2, child.2 ≠ [])
    (hrec : rootEntry out.1 ++ out.2.flatMap restore = entries) : Expands entries out := by
  refine ⟨hroot, hs, ?_, ?_, hrec⟩
  · intro child hm
    exact ⟨hn child hm, by rw [← hrec, bucket_root, bucket_present _ child hs hm]⟩
  · intro byte hb
    by_contra! hmissing
    exact hb (by rw [← hrec, bucket_root, bucket_absent _ _ hmissing])

/-- A successful key equality in the range determines the unique lookup result.
    This is the client-facing lookup spec, independent of the search algorithm. -/
theorem lookup_of_mem (entries : List (Entry V)) (e : Entry V)
    (hd : (entries.map Prod.fst).Nodup) (hm : e ∈ entries) : lookup e.1 entries = some e.2 := by
  induction entries with
  | nil => simp at hm
  | cons f fs ih =>
    rcases List.mem_cons.mp hm with rfl | ht
    · simp [lookup]
    · have hne : f.1 ≠ e.1 := by
        intro he
        exact (List.nodup_cons.mp hd).1 (he ▸ List.mem_map_of_mem ht)
      simpa [lookup, hne] using ih (List.nodup_cons.mp hd).2 ht

theorem lookup_none_iff (entries : List (Entry V)) (name : Key) :
    lookup name entries = none ↔ ∀ e ∈ entries, e.1 ≠ name := by
  simp [lookup, List.find?_eq_none]

end SortedVectorProof
