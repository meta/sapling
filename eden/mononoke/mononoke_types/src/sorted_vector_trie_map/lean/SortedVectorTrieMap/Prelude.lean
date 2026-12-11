/-
Copyright (c) Meta Platforms, Inc. and affiliates.

This software may be used and distributed according to the terms of the
GNU General Public License version 2.
-/

import AllocModels.Prelude
import CoreModels.Prelude
import SmallvecModels.Prelude
import AnyhowModels.Error
import SortedVectorTrieMap.Funs

namespace SortedVectorProof.Rust

open Aeneas Aeneas.Std SmallvecModels
open Aeneas.Std.alloc.vec
open mononoke_types.sorted_vector_trie_map.SortedVectorTrieMap (expand)

abbrev Trie := mononoke_types.sorted_vector_trie_map.SortedVectorTrieMap
abbrev RawKey := SmallVec (Array U8 24#usize) U8
abbrev RawEntry (V : Type) := RawKey × V
abbrev Edge (V : Type) := U8 × Trie V
abbrev Iter (V : Type) := core.iter.adapters.enumerate.Enumerate (core.slice.iter.Iter (RawEntry V))
abbrev Out (V : Type) := core.result.Result (Option V × Vec (Edge V)) anyhow.Error

abbrev firstClosure (inst : core.clone.Clone V) :=
  expand.closure.Insts.CoreOpsFunctionFnOnceTupleShared0PairSmallVecArrayU824U8VU8 inst
abbrev endClosure (inst : core.clone.Clone V) :=
  expand.closure_1.Insts.CoreOpsFunctionFnOnceTupleShared0PairSmallVecArrayU824U8VU8 inst
abbrev expectClosure (inst : core.clone.Clone V) :=
  expand.closure_2.Insts.CoreOpsFunctionFnOnceTupleShared0PairSmallVecArrayU824U8VU8 inst

namespace FirstClosure
export mononoke_types.sorted_vector_trie_map.SortedVectorTrieMap.expand.closure.Insts.CoreOpsFunctionFnOnceTupleShared0PairSmallVecArrayU824U8VU8 (call_once)
end FirstClosure

namespace EndClosure
export mononoke_types.sorted_vector_trie_map.SortedVectorTrieMap.expand.closure_1.Insts.CoreOpsFunctionFnOnceTupleShared0PairSmallVecArrayU824U8VU8 (call_once)
end EndClosure

namespace ExpectClosure
export mononoke_types.sorted_vector_trie_map.SortedVectorTrieMap.expand.closure_2.Insts.CoreOpsFunctionFnOnceTupleShared0PairSmallVecArrayU824U8VU8 (call_once)
end ExpectClosure

abbrev keyArray := mononoke_types.Array.Insts.SmallvecArray

end SortedVectorProof.Rust
