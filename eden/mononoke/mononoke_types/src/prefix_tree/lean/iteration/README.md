# PrefixTree iteration

[`EntriesCorrect.lean`](PrefixTreeIteration/EntriesCorrect.lean) proves `into_iter_entries`: the actual `into_iter` followed by repeated `next` yields exactly the bindings of the tree, in increasing key order, and then stays exhausted. The bindings are given by `lookup`, which has the definition in [`LookupSpec.lean`](../PrefixTree/LookupSpec.lean) over this library's translation. The theorem assumes two things. Child maps are sorted, as in a real `BTreeMap`. Keys and the tree's depth fit in `usize`, as they do in memory. It needs no traversal witness: it builds the one that `intoIter_walk` takes.

[`IteratorCorrect.lean`](PrefixTreeIteration/IteratorCorrect.lean) connects actual `into_iter` and repeated `next` to the ordered depth-first stream, given a finite traversal witness with `usize`-representable lengths. The iterator uses a separate extraction: translating `Option::branch` emits a forward-only declaration where the call on `Option<&mut _>` needs writeback. Its model, in this library, returns the updated `Some` payload. The other models come from `third-party/aeneas/models`: slice `last_mut` and `fold` abstract slice-pointer traversal; `Vec::pop` abstracts the buffer's last-element removal, and the excluded `smallvec` crate's operations observe the sequence of elements, not its storage layout or allocation. The `sample_walk` theorem covers the empty key, a compressed child, a valueless child, and a later sibling.

[`Prelude.lean`](PrefixTreeIteration/Prelude.lean) gives short names to this extraction’s
tree, state and iterator operations. `MutOption.branch` is the local writeback model, not
the shared by-value `RustOption.branch`.

These proofs build in fbsource, which holds the Lean toolchain, the Aeneas translator and the shared models:

```sh
buck2 build @fbcode//mode/opt --prefer-local \
  'fbcode//eden/mononoke/mononoke_types/src/prefix_tree/lean/iteration:prefix_tree_iteration_proof[lean]'
```
