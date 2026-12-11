# TrieMap correctness

`ExpandCorrect.lean` checks the actual Rust `expand` against its optional root value and ordered immediate subtrees. `ExtractPrefixCorrect.lean` checks that `extract_prefix` returns the whole reached subtree, distinguishing a missing edge from a present empty subtree. The empty prefix returns the input trie.

Aeneas models Rust's standard library. Its library has no models for `Option::branch` or `Option::from_residual`, so the models copy Aeneas's translation of their Rust bodies at the pinned toolchain; the residual body uses Lean models of the `Option` discriminant and the Rust `assume` intrinsic. `BTreeMap` and its owning iterator are modelled: Rust removal and iteration reach raw node traversal, rebalancing and deallocation. The model assumes the ordered-map API and does not verify storage, allocation or destructor effects. Aeneas supplies its own `Vec::from_iter` implementation rather than verifying Rust's allocation and writes. The models come from `third-party/aeneas/models`.

[`Prelude.lean`](TrieMap/Prelude.lean) gives short names to this extraction’s trie type and
generated iterator and expansion operations.

These proofs build in fbsource, which holds the Lean toolchain, the Aeneas translator and the shared models:

```sh
buck2 build @fbcode//mode/opt --prefer-local \
  'fbcode//eden/mononoke/mononoke_types/src/trie_map/lean:trie_map_proof[lean]'
```
