/-
Copyright (c) Meta Platforms, Inc. and affiliates.

This software may be used and distributed according to the terms of the
GNU General Public License version 2.
-/

import SortedVectorTrieMap.Scan

namespace SortedVectorProof

/-- The bounded immutable data visible through the Rust `Arc<Vec<_>>` is a
    list. Coordinates and the prefix offset, not sharing/refcounts, are observed. -/
structure RangeView (V : Type) where
  backing : List (Entry V)
  depth : Nat
  start : Nat
  stop : Nat

def RangeView.entries (view : RangeView V) : List (Entry V) :=
  project view.depth (window view.backing view.start view.stop)

def RangeView.Valid (view : RangeView V) (stem : Key) : Prop :=
  view.depth = stem.length ∧ SortedVectorProof.Valid view.backing view.start view.stop stem

theorem window_length (entries : List α) {start stop : Nat}
    (hstop : stop ≤ entries.length) :
    (window entries start stop).length = stop - start := by
  simp [window, Nat.min_eq_left (show stop - start ≤ entries.length - start by omega)]

theorem window_map (f : α → β) (entries : List α) (start stop : Nat) :
    (window entries start stop).map f = window (entries.map f) start stop := by
  simp [window]

theorem window_nest (entries : List α) {base stop left right : Nat}
    (hbase : base ≤ left) (hlr : left ≤ right) (hright : right ≤ stop) :
    window (window entries base stop) (left - base) (right - base) =
      window entries left right := by
  unfold window
  rw [List.drop_take, List.take_take, List.drop_drop]
  congr 2 <;> omega

theorem window_drop (entries : List α) (start stop n : Nat) :
    (window entries start stop).drop n = window entries (start + n) stop := by
  simp only [window, List.drop_take, List.drop_drop]
  rw [show stop - start - n = stop - (start + n) by omega]

theorem project_succ (depth : Nat) (entries : List (Entry V)) :
    project (depth + 1) entries = project 1 (project depth entries) := by
  simp only [project, List.map_map]
  exact List.map_congr_left (fun ⟨key, _⟩ _ => by simp)

def tagOf (e : Entry V) : Tagged V :=
  (e.1.head?.getD 0, (e.1.drop 1, e.2))

private theorem tagged_map (entries : List (Entry V))
    (hne : ∀ e ∈ entries, e.1 ≠ []) : tagged entries = entries.map tagOf := by
  induction entries with
  | nil => rfl
  | cons e es ih =>
    have hes := ih (fun e he => hne e (List.mem_cons_of_mem _ he))
    rcases e with ⟨key, value⟩
    cases key with
    | nil => exact (hne ([], value) (by simp) rfl).elim
    | cons _ _ => simp only [tagged, List.filterMap_cons, List.head?_cons, Option.map_some,
        List.map_cons, tagOf, Option.getD_some, List.cons.injEq, true_and]; exact hes

private theorem scan_bounds (current : Byte) {start index : Nat} (hi : start < index)
    (todo : List Byte) (s : Span) (hs : s ∈ scan current start index todo) :
    start ≤ s.start ∧ s.start < s.stop ∧ s.stop ≤ index + todo.length := by
  induction todo generalizing current start index with
  | nil =>
    simp only [scan, List.mem_singleton] at hs
    subst s
    exact ⟨le_rfl, hi, by simp⟩
  | cons byte rest ih =>
    simp only [scan] at hs
    split at hs
    · have := ih current (show start < index + 1 by omega) hs
      simp only [List.length_cons]
      omega
    · rcases List.mem_cons.mp hs with rfl | ht
      · exact ⟨le_rfl, hi, Nat.le_add_right _ _⟩
      · have := ih byte (show index < index + 1 by omega) ht
        simp only [List.length_cons]
        omega

theorem spans_bounds (base : Nat) (labels : List Byte) (s : Span)
    (hs : s ∈ spans base labels) :
    base ≤ s.start ∧ s.start < s.stop ∧ s.stop ≤ base + labels.length := by
  cases labels with
  | nil => simp [spans] at hs
  | cons byte rest =>
    simp only [spans] at hs
    split at hs
    · simp only [List.mem_singleton] at hs
      subst s
      simp
    · have := scan_bounds byte (show base < base + 1 by omega) rest s hs
      simp only [List.length_cons]
      omega

/-- Input to the Rust fast/slow path, after the optional root has been read. -/
def remaining (view : RangeView V) : List (Tagged V) := tagged (splitRoot view.entries).2

def dataStart (view : RangeView V) : Nat :=
  view.start + (splitRoot view.entries).1.toList.length

theorem remaining_raw (view : RangeView V) {stem : Key} (hv : view.Valid stem) :
    remaining view = (project view.depth (window view.backing (dataStart view) view.stop)).map tagOf := by
  have hs := relative_sorted hv.2
  rw [← hv.1] at hs
  change view.entries.Pairwise _ at hs
  obtain ⟨_, _, _, hne⟩ := splitRoot_correct view.entries hs
  rw [remaining, tagged_map _ hne]
  congr 1
  have he : (splitRoot view.entries).2 = view.entries.drop (splitRoot view.entries).1.toList.length := by
    cases h : view.entries with
    | nil => rfl
    | cons e es => rcases e with ⟨(_ | _), v⟩ <;> rfl
  rw [he, dataStart, RangeView.entries, project, ← List.map_drop, window_drop]
  rfl

theorem dataStart_add_remaining_length (view : RangeView V) {stem : Key} (hv : view.Valid stem) :
    dataStart view + (remaining view).length = view.stop := by
  have hs := relative_sorted hv.2
  rw [← hv.1] at hs
  change view.entries.Pairwise _ at hs
  obtain ⟨_, hrec, _, hne⟩ := splitRoot_correct view.entries hs
  have hl := congrArg List.length hrec
  have hlen : view.entries.length = view.stop - view.start := by
    simp only [RangeView.entries, project, List.length_map, window_length _ hv.2.stop_le_length]
  simp only [List.length_append, rootEntry, List.length_map, hlen] at hl
  rw [remaining, tagged_map _ hne, List.length_map, dataStart]
  have := hv.2.start_le_stop
  omega

theorem observeSpan (view : RangeView V) {stem : Key} (hv : view.Valid stem) (s : Span)
    (hstart : dataStart view ≤ s.start) (hspan : s.start ≤ s.stop) (hstop : s.stop ≤ view.stop) :
    spanChild view.backing view.depth s = relativeSpan (remaining view) (dataStart view) s := by
  simp only [spanChild, relativeSpan, remaining_raw view hv, ← window_map, List.map_map]
  change (s.byte, project (view.depth + 1) (window view.backing s.start s.stop)) =
    (s.byte, project 1 (window (project view.depth (window view.backing (dataStart view) view.stop))
      (s.start - dataStart view) (s.stop - dataStart view)))
  rw [project_succ, show window (project view.depth
    (window view.backing (dataStart view) view.stop)) (s.start - dataStart view) (s.stop - dataStart view) =
      project view.depth (window (window view.backing (dataStart view) view.stop)
        (s.start - dataStart view) (s.stop - dataStart view)) by
      simp only [project, window_map]]
  rw [window_nest _ hstart hspan hstop]

/-- The proof's low-level target: root observation plus absolute spans. The
    generated Lean code can refine this without recasting the Rust data path
    as a filter-based algorithm. -/
def expandShape (view : RangeView V) : Option V × List Span :=
  ((splitRoot view.entries).1, spans (dataStart view) ((remaining view).map Prod.fst))

theorem expandShape_bounds (view : RangeView V) {stem : Key} (h : view.Valid stem)
    (s : Span) (hm : s ∈ (expandShape view).2) :
    dataStart view ≤ s.start ∧ s.start < s.stop ∧ s.stop ≤ view.stop := by
  obtain ⟨ha, hb, hc⟩ := spans_bounds _ _ s hm
  simpa only [List.length_map, dataStart_add_remaining_length view h] using And.intro ha (And.intro hb hc)

theorem expandShape_correct (view : RangeView V) {stem : Key} (h : view.Valid stem) :
    Expands view.entries ((expandShape view).1, (expandShape view).2.map (spanChild view.backing view.depth)) := by
  have hs := relative_sorted h.2
  rw [← h.1] at hs
  have heq : (expandShape view).2.map (spanChild view.backing view.depth) =
      (scanExpansion view.start view.entries).2 := by
    change (expandShape view).2.map (spanChild view.backing view.depth) =
      (expandShape view).2.map (relativeSpan (remaining view) (dataStart view))
    exact List.map_congr_left fun s hm => by
      obtain ⟨ha, hb, hc⟩ := expandShape_bounds view h s hm
      exact observeSpan view h s ha (le_of_lt hb) hc
  rw [heq]
  exact scanExpansion_correct view.start view.entries hs

end SortedVectorProof
