# PrefixTree correctness

[`Represents.lean`](PrefixTree/Represents.lean) states what the tree does as a map. A tree represents the map that its lookups give, which is a set of keys when the values are `()`. Take any tree representing a map `S`, including one built by assigning the public fields. Then `insert`, `get_or_insert_default` and `clear` succeed and give a tree representing the same operation applied to `S`. `get_or_insert_default` returns the value of the key in `S` or the default, and writing any value through the returned borrow binds the key to it. `get` answers as `S` does. `Edit.run_represents` states this as one theorem over these operations.

`is_empty` and the children of `expand` describe `S` exactly on well-formed trees. In a well-formed tree, each child map is sorted by byte, every child holds a key, and a tree without keys has no stem. `Default`, `clear` and both insertion paths return well-formed trees. On every tree, `is_empty` returning `true` means that `S` is empty, and the children that `expand` returns hold the keys of `S` below each byte, as a child map would. Keys are byte slices. The value default must succeed, because Rust evaluates `Default::default()` before inserting. The model does not observe destructor side effects or allocation failure.

[`MapCorrect.lean`](PrefixTree/MapCorrect.lean) follows: starting from `Default`, after any sequence of these operations, `get` and `is_empty` agree with the finite map.

The lookup, mutation, and expansion lemmas use one generated `PrefixTree` type. [`ExpandCorrect.lean`](PrefixTree/ExpandCorrect.lean) checks the returned root value and ordered child subtrees, including the case where a compressed stem exposes one edge.

## Dependency boundary

Aeneas models Rust's standard library. Charon translates every other reachable dependency body except the `exclude` patterns in `BUCK`. The models in the table come from the shared libraries in `third-party/aeneas/models`: `CoreModels` and `AllocModels` for the standard library and `SmallvecModels` for `smallvec`.

| Dependency | Why it is extracted or modelled |
| --- | --- |
| `smallvec::Array::size` for arrays | Extracted from Rust. |
| Reference/slice `AsRef`, slice `SlicePattern::as_slice`, `mem::take`, `Option::{as_deref,default,branch,from_residual}` | Aeneas's standard library has no models for these. The models copy Aeneas's translation of the Rust bodies at the pinned toolchain. `from_residual` uses models of the `Option` discriminant and the `assume` intrinsic from optimized MIR. A false `assume` is undefined behaviour, not success. |
| `slice::split_first`, `slice::strip_prefix` | Aeneas rejects `PtrMetadata` on a shared slice borrow in their Rust bodies (respectively `core/src/slice/mod.rs:199` and `:2699`). The models specify the sequence split and prefix match without pointer metadata. |
| `Iterator::count`, specialized slice `count` | Transparent iterator probes hit an unsupported signature in `Iterator::fold` and an invalid bottom read in `Option::from_residual`; the specialized slice count fails on a global access in its pointer-based iterator implementation. The current Lean interface describes the checked prefix-length computation. |
| `Option::get_or_insert` | Its outer Rust body translates, but including `get_or_insert_with` reaches an unsupported unit constant in the `FnOnce` call. Replacing only the outer wrapper would move the handwritten writeback to `get_or_insert_with`. The model returns the old value or the default and reinstalls the supplied value in `Some`. |
| `Box::default` | The `Box::default` path fails on the transmute from `*mut u8` to a boxed `MaybeUninit`. Boxing is abstracted away. |
| `SmallVec` construction, indexing and mutation (excluded) | The default `smallvec` build uses a union for inline/heap storage, which Aeneas rejects; dereference and indexing reach raw-pointer slice construction. The model exposes sequence contents; it does not prove storage, capacity changes or allocation. |
| `BTreeMap`, `Entry`, and its owning iterator | Model the tree as ordered, distinct key/value entries. Lookup and mutable lookup share one model; entry writeback updates only the selected key. Compiling the outer `get` against an opaque map fails while inspecting its fields. Making the representation transparent would reach raw node traversal, rebalancing and deallocation. The model assumes the standard map contract and does not verify the storage implementation. |

[`Prelude.lean`](PrefixTree/Prelude.lean) gives short names to the generated tree, child map
and the operations used by the lookup, mutation and expansion proofs.

These proofs build in fbsource, which holds the Lean toolchain, the Aeneas translator and the shared models:

```sh
buck2 build @fbcode//mode/opt --prefer-local \
  'fbcode//eden/mononoke/mononoke_types/src/prefix_tree/lean:prefix_tree_proof[lean]'
```
