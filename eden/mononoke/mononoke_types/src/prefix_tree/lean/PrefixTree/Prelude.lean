/-
Copyright (c) Meta Platforms, Inc. and affiliates.

This software may be used and distributed according to the terms of the
GNU General Public License version 2.
-/

import AllocModels.Prelude
import CoreModels.Prelude
import SmallvecModels.Prelude
import PrefixTree.Funs

namespace Mononoke.PrefixTreeProof

open Aeneas Aeneas.Std AllocModels mononoke_types
open Aeneas.Std.alloc.collections.btree.map

abbrev Tree := prefix_tree.PrefixTree
abbrev Edge (V : Type) := U8 × Tree V
abbrev ChildMap (V : Type) := BTreeMap U8 (Tree V) Global
abbrev allocatorClone := mononoke_types.alloc.alloc.Global.Insts.CoreAllocAllocatorClone
abbrev treeDefault (V : Type) := prefix_tree.PrefixTree.Insts.CoreDefaultDefault V

export prefix_tree (common_prefix)

namespace Tree
export prefix_tree.PrefixTree (mk)
end Tree

namespace TreeOps
export prefix_tree.PrefixTree («prefix» value edges get get_loop insert get_or_insert_default clear is_empty expand)
export prefix_tree.PrefixTree.Insts.CoreDefaultDefault (default)
end TreeOps

namespace GetLoop
export prefix_tree.PrefixTree.get_loop (body)
end GetLoop

namespace ExpandValue
export prefix_tree.PrefixTree.expand.closure.Insts.CoreOpsFunctionFnOnceTupleBoxV (call_once)
end ExpandValue

namespace ChildMapIter
export mononoke_types.alloc.collections.btree.map.IntoIter.Insts (CoreIterTraitsIteratorIteratorPair)
end ChildMapIter

abbrev childMapIter (V : Type) := ChildMapIter.CoreIterTraitsIteratorIteratorPair U8 (Tree V) allocatorClone

namespace CommonPrefix

abbrev Pred := prefix_tree.common_prefix.closure
abbrev It := core.slice.iter.Iter U8
abbrev PairIt := core.iter.adapters.zip.Zip It It
abbrev TW := core.iter.adapters.take_while.TakeWhile PairIt Pred
abbrev iter := core.iter.traits.iterator.IteratorSliceIter U8
abbrev pairIter := core.iter.adapters.zip.Zip.Insts.CoreIterTraitsIteratorIteratorPair iter iter
abbrev pred :=
  prefix_tree.common_prefix.closure.Insts.CoreOpsFunctionFnMutTupleShared2PairShared0U8Shared1U8Bool
abbrev takeIter :=
  core.iter.adapters.take_while.TakeWhile.Insts.CoreIterTraitsIteratorIterator pairIter pred
abbrev count := core.iter.traits.iterator.Iterator.count.default.count takeIter

namespace Predicate
export prefix_tree.common_prefix.closure.Insts.CoreOpsFunctionFnMutTupleShared2PairShared0U8Shared1U8Bool (call_mut)
end Predicate

namespace TakeWhileInst
export core.iter.adapters.take_while.TakeWhile.Insts.CoreIterTraitsIteratorIterator (next)
end TakeWhileInst

namespace ZipInst
export core.iter.adapters.zip.Zip.Insts.CoreIterTraitsIteratorIteratorPair (next)
end ZipInst

namespace SliceIter
export core.slice.iter.IteratorSliceIter (next)
end SliceIter

end CommonPrefix
end Mononoke.PrefixTreeProof

namespace Mononoke.ExpansionSpec
export Mononoke.PrefixTreeProof (Tree Edge)
end Mononoke.ExpansionSpec

namespace Mononoke.PrefixTree
export Mononoke.PrefixTreeProof (Tree Edge)
end Mononoke.PrefixTree

namespace Mononoke.PrefixTreeMutation.Pinned
export Mononoke.PrefixTreeProof (Tree ChildMap)
end Mononoke.PrefixTreeMutation.Pinned
