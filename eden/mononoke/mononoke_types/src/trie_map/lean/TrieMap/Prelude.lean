/-
Copyright (c) Meta Platforms, Inc. and affiliates.

This software may be used and distributed according to the terms of the
GNU General Public License version 2.
-/

import AllocModels.Prelude
import CoreModels.Prelude
import TrieMap.Funs

namespace Mononoke.TrieMapSpec

open Aeneas Aeneas.Std

abbrev Trie := mononoke_types.trie_map.TrieMap
abbrev Edge (V : Type u) := U8 × Trie V
abbrev allocatorClone := mononoke_types.alloc.alloc.Global.Insts.CoreAllocAllocatorClone

namespace TrieOps
export mononoke_types.trie_map.TrieMap (expand extract_prefix extract_prefix_loop)
end TrieOps

namespace ExtractLoop
export mononoke_types.trie_map.TrieMap.extract_prefix_loop (body)
end ExtractLoop

namespace ExpandValue
export mononoke_types.trie_map.TrieMap.expand.closure.Insts.CoreOpsFunctionFnOnceTupleBoxV (call_once)
end ExpandValue

namespace EdgeIter
export mononoke_types.alloc.collections.btree.map.IntoIter.Insts (CoreIterTraitsIteratorIteratorPair)
end EdgeIter

abbrev edgeIter (V : Type) := EdgeIter.CoreIterTraitsIteratorIteratorPair U8 (Trie V) allocatorClone

end Mononoke.TrieMapSpec
