/-
Copyright (c) Meta Platforms, Inc. and affiliates.

This software may be used and distributed according to the terms of the
GNU General Public License version 2.
-/

import AllocModels.Prelude
import CoreModels.Prelude
import SmallvecModels.Prelude
import PrefixTreeIteration.Funs

namespace Mononoke.PrefixTreeIteration

open Aeneas Aeneas.Std
open AllocModels SmallvecModels
open Aeneas.Std.alloc.collections.btree.map (IntoIter)

abbrev Tree := mononoke_types.prefix_tree.PrefixTree
abbrev State := mononoke_types.prefix_tree.PrefixTreeIntoIter
abbrev Stem := SmallVec (Array U8 24#usize) U8
abbrev Edges (V : Type) := IntoIter U8 (Tree V) Global

namespace Tree
export mononoke_types.prefix_tree.PrefixTree (mk)
namespace mk
export mononoke_types.prefix_tree.PrefixTree.mk (sizeOf_spec)
end mk
end Tree

namespace TreeFields
export mononoke_types.prefix_tree.PrefixTree («prefix» value edges)
end TreeFields

namespace FromTree
export mononoke_types.prefix_tree.PrefixTree.Insts.CoreIterTraitsCollectIntoIteratorPairSmallVecArrayU824U8VPrefixTreeIntoIter (into_iter)
end FromTree

namespace TreeIter
export mononoke_types.prefix_tree.PrefixTreeIntoIter.Insts.CoreIterTraitsIteratorIteratorPairSmallVecArrayU824U8V (next next_loop)
export mononoke_types.prefix_tree.PrefixTreeIntoIter.Insts.CoreIterTraitsIteratorIteratorPairSmallVecArrayU824U8V.next_loop (body)
end TreeIter

namespace FoldStem
export mononoke_types.prefix_tree.IteratorPrefixTreeIntoIterPairSmallVecArrayU824U8V.next.closure.Insts.CoreOpsFunctionFnMutPairSmallVecArrayU824U8Shared0SmallVecArrayU824U8SmallVecArrayU824U8 (call_mut)
end FoldStem

-- This is the writeback model from FunsExternal, not the by-value Option model.
namespace MutOption
export mononoke_types.core.option.Option.Insts.CoreOpsTry_traitTry (branch)
end MutOption

abbrev intoIter {V : Type} := @FromTree.into_iter V
abbrev next {V : Type} := @TreeIter.next V
abbrev body {V : Type} := @TreeIter.body V
abbrev loopFn {V : Type} := @TreeIter.next_loop V

end Mononoke.PrefixTreeIteration
