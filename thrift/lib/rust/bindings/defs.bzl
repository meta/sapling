# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#     http://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.

load("@fbcode_macros//build_defs:native_rules.bzl", "buck_genrule")
load("@fbcode_macros//build_defs/lib:rust_oss.bzl", "rust_oss")
load("@fbsource//xplat/thrift:defs.bzl", "thrift_rust_library")

# Buck's deps(expr, depth, filter) requires a numeric depth when passing a filter;
# >= 1_000_000_000 means unbounded.
_UNBOUNDED = 1000000000

_BINDING_VISIBILITY = [
    "fbcode//thrift/lib/rust/bindings/...",
    "fbcode//thrift/lib/rust/client/...",
    "fbsource//xplat/thrift/lib/rust/bindings/...",
    "fbsource//xplat/thrift/lib/rust/client/...",
]

_GENERATE_CMD_TEMPLATE = """
set -e
targets="$(query_targets "{codegen}")"
[ -n "$targets" ] || {{ echo "No Thrift targets found for {client_target}" >&2; exit 1; }}
mkdir -p "$OUT"
for dir in $(query_outputs "{includes}"); do
    cp -RLf "$dir"/* .
done
for target in $targets; do
    idl=${{target##*-rust-}}
    name=${{idl##*/}}; name=${{name%.thrift}}
    pkg=${{target#fbcode//}}; pkg=${{pkg%:*}}
    [ ! -e "$OUT/$name" ] || {{ echo "Duplicate binding name: $name ($target)" >&2; exit 1; }}
    mkdir "$OUT/$name"
    $(exe fbsource//xplat/thrift/compiler:thrift) --gen mstch_rust -I . -out "$OUT/$name" "$pkg/$idl"
    rm "$OUT/$name/client.rs" "$OUT/$name/server.rs" "$OUT/$name/mock.rs" "$OUT/$name/errors.rs" \
       "$OUT/$name/namespace-rust" "$OUT/$name/namespace-cpp2" "$OUT/$name/service-names"
done
"""

def bindings_genrule(name: str = "generate", client_target: str = "fbcode//thrift/lib/rust/client:nativeclient"):
    """Defines a genrule that regenerates checked-in Thrift Rust bindings for `client_target`."""
    thrift_deps = (
        "attrfilter(labels, thrift_library-rust, "
        + "deps(filter('^fbcode//thrift/', deps('{}', 1, target_deps())), ".format(client_target)
        + "{}, kind(rust_library, target_deps())))".format(_UNBOUNDED)
    )
    codegen = "filter('-rust-.*[.]thrift$', deps({}, 1, target_deps()))".format(thrift_deps)
    includes = "filter('-thrift-includes$', deps({}, 1, target_deps()))".format(codegen)

    buck_genrule(
        name = name,
        out = "generated",
        cmd = _GENERATE_CMD_TEMPLATE.format(
            client_target = client_target,
            codegen = codegen,
            includes = includes,
        ),
        compatible_with = ["ovr_config//:none"] if rust_oss.is_oss_build() else [],
    )

def binding_crate(name: str, deps: list[str] = [], subdir: str | None = None, pkg_name: str | None = None):
    """Defines a checked-in Thrift binding crate used by OSS builds (`dev-rust-oss` and Cargo)."""
    base = name.rstrip("_")
    gen_dir = subdir or base
    cargo_pkg = pkg_name or "fbthrift-bindings-" + base.replace("_", "-")
    named_deps = {dep.rstrip("_") + "__types": ":" + dep for dep in deps}

    thrift_rust_library(
        name = name,
        srcs = [
            "generated/{}/consts.rs".format(gen_dir),
            "generated/{}/services.rs".format(gen_dir),
            "generated/{}/types.rs".format(gen_dir),
        ],
        autocargo = {
            "cargo_toml_config": {
                "package": {
                    "name": cargo_pkg,
                    "publish": False,
                },
            },
            "cargo_toml_dir": "generated/{}".format(gen_dir),
        },
        crate = name,
        crate_root = "generated/{}/types.rs".format(gen_dir),
        doctests = False,
        named_deps = named_deps,
        unittests = False,
        visibility = _BINDING_VISIBILITY,
        deps = [
            "fbsource//third-party/rust:anyhow",
            "fbsource//third-party/rust:ref-cast",
            "//thrift/lib/rust:fbthrift",
        ],
    )
