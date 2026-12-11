# SortedVectorTrieMap expansion

For a valid range of distinct, lexicographically sorted keys with a common stem, `ExpandCorrect.lean` checks that the extracted Rust `expand` returns the empty-suffix value and one nonempty child per next byte, in ascending order. The supplied `Clone` operation must succeed and preserve the observed value without changing the backing values.

Charon and Aeneas extract the `smallvec::Array::size` implementation. Aeneas models Rust's standard library; its library has no model for `Option::eq`, so the model copies Aeneas's translation of the Rust body at the pinned toolchain. The models come from `third-party/aeneas/models`. The remaining external boundaries are:

- Slice `first`, `last` and `split_first`: the pinned Aeneas rejects `PtrMetadata` on the shared slice borrows in their Rust bodies.
- `Arc` and its `Clone`/`Deref`: the model exposes the shared payload. Rust refcounts use atomic updates and the payload access goes through `NonNull`; the proof does not establish reference counting, thread safety or absence of overflow.
- `SmallVec`, its length and indexing (excluded): the configured crate uses a union for inline/heap storage; strict Aeneas rejects it. The proof models the sequence of elements, not storage, allocation or pointer arithmetic.
- `anyhow::Error` (excluded): the opaque payload appears in the result type only. `expand` does not construct it; its representation is not observed.

[`Prelude.lean`](SortedVectorTrieMap/Prelude.lean) gives short names to the translated trie,
raw keys, and the generated closures used by `expand`.

These proofs build in fbsource, which holds the Lean toolchain, the Aeneas translator and the shared models:

```sh
buck2 build @fbcode//mode/opt --prefer-local \
  'fbcode//eden/mononoke/mononoke_types/src/sorted_vector_trie_map/lean:sorted_vector_trie_proof[lean]'
```
