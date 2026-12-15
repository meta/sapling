# Rust client bindings

Checked-in Rust Thrift bindings generated from `nativeclient`'s public Thrift
dependencies.

## Regenerate

From the fbsource root:

```sh
buck2 build fbcode//thrift/lib/rust/bindings:generate --show-full-json-output
```

Replace `generated/` with the output directory printed by Buck, then run
`arc autocargo` to regenerate the `Cargo.toml` manifests. Do not edit generated
files by hand.
