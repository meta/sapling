# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

  $ . "${TEST_FIXTURES}/library.sh"

Derived data configured as regenerations: unodes ENABLED, skeleton_manifests BACKFILL:
  $ DERIVED_DATA_STATES=1 ENABLED_DERIVED_DATA="unodes" OTHER_DERIVED_DATA="skeleton_manifests" setup_common_config
  $ CONFIG="$TESTTMP/mononoke-config/repos/repo/server.toml"

  $ testtool_drawdag -R repo << 'EOF'
  > C
  > |
  > B
  > |
  > A
  > EOF
  A=* (glob)
  B=* (glob)
  C=* (glob)

An ENABLED type is in the default config:
  $ mononoke_admin derived-data -R repo derive -T unodes -i $C
  $ mononoke_admin derived-data -R repo exists -T unodes -i $C
  Derived: * (glob)

A BACKFILL type is derived only on request, with the `_available` config:
  $ mononoke_admin derived-data -R repo derive -T skeleton_manifests -i $B
  Error: Derivation of skeleton_manifests is not enabled for repo=repo repoid=0
  [1]
  $ mononoke_admin derived-data -R repo -c _available derive -T skeleton_manifests -i $B
  $ mononoke_admin derived-data -R repo -c _available exists -T skeleton_manifests -i $B
  Derived: * (glob)

Rolling it out: at DERIVED, readers that look for it read it where it exists,
but the default config doesn't derive it yet:
  $ sed -i 's/^regenerations.r1.state = 1$/regenerations.r1.state = 5/' "$CONFIG"
  $ mononoke_admin derived-data -R repo derive -T skeleton_manifests -i $C
  Error: Derivation of skeleton_manifests is not enabled for repo=repo repoid=0
  [1]

At ENABLED every reader reads it, and it is in the default config:
  $ sed -i 's/^regenerations.r1.state = 5$/regenerations.r1.state = 8/' "$CONFIG"
  $ mononoke_admin derived-data -R repo derive -T skeleton_manifests -i $C
  $ mononoke_admin derived-data -R repo exists -T skeleton_manifests -i $C
  Derived: * (glob)

At FROZEN it is read by default but never derived: what exists is read, and a
commit without it fails instead of being derived:
  $ sed -i '/^\[derived_data_config.types.skeleton_manifests\]$/{n;s/state = 8$/state = 6/}' "$CONFIG"
  $ testtool_drawdag -R repo << 'EOF'
  > Z
  > EOF
  Z=* (glob)
  $ mononoke_admin derived-data -R repo derive -T skeleton_manifests -i $C
  $ mononoke_admin derived-data -R repo exists -T skeleton_manifests -i $C
  Derived: * (glob)
  $ mononoke_admin derived-data -R repo derive -T skeleton_manifests -i $Z
  Error: skeleton_manifests is FROZEN in repo=repo repoid=0: it is read but never derived
  [1]
  $ sed -i '/^\[derived_data_config.types.skeleton_manifests\]$/{n;s/state = 6$/state = 8/}' "$CONFIG"

A type whose dependencies are not on enough stops the config loading:
  $ cp "$CONFIG" "$TESTTMP/server.toml.good"
  $ cat >> "$CONFIG" <<EOF
  > [derived_data_config.types.inferred_copy_from]
  > regenerations.r1.state = 8
  > EOF
  $ mononoke_admin derived-data -R repo exists -T unodes -i $C 2>&1 | grep -o "inferred_copy_from is ENABLED.*" | sort -u
  inferred_copy_from is ENABLED, so its dependency content_manifests must be ENABLED, not OFF

A regeneration derived from a regeneration of a dependency that isn't the one
on stops the config loading too:
  $ cp "$TESTTMP/server.toml.good" "$CONFIG"
  $ cat >> "$CONFIG" <<EOF
  > [derived_data_config.types.fastlog]
  > regenerations.r1.state = 5
  > regenerations.r1.derived_from.unodes = "r2"
  > EOF
  $ mononoke_admin derived-data -R repo exists -T unodes -i $C 2>&1 | grep -o "fastlog.*unodes r2.*" | sort -u
  fastlog is DERIVED, so its dependency unodes r2 must be SHADOW, DERIVED or ENABLED, not OFF

A spec migrating to regenerations sets both forms. Its named enabled config is
still the one new commits are derived with, and `_default` and `_available` are
served beside its named configs. Here the named config derives only unodes,
while the regenerations also derive skeleton_manifests:
  $ cp "$TESTTMP/server.toml.good" "$CONFIG"
  $ sed -i 's/^\[derived_data_config\]$/[derived_data_config]\nenabled_config_name = "default"/' "$CONFIG"
  $ cat >> "$CONFIG" <<EOF
  > [derived_data_config.available_configs.default]
  > types = ["unodes"]
  > EOF
  $ testtool_drawdag -R repo << 'EOF'
  > E
  > |
  > D
  > EOF
  D=* (glob)
  E=* (glob)
  $ mononoke_admin derived-data -R repo derive -T skeleton_manifests -i $D
  Error: Derivation of skeleton_manifests is not enabled for repo=repo repoid=0
  [1]
  $ mononoke_admin derived-data -R repo -c _default derive -T skeleton_manifests -i $D
  $ mononoke_admin derived-data -R repo -c default derive -T unodes -i $D

`scm/mononoke:derived_data_migration_configs` moves the repo to `_default`:
  $ merge_just_knobs <<EOF
  > {
  >   "bools": {
  >     "scm/mononoke:derived_data_migration_configs": true
  >   }
  > }
  > EOF
  $ mononoke_admin derived-data -R repo derive -T skeleton_manifests -i $E
  $ mononoke_admin derived-data -R repo exists -T skeleton_manifests -i $E
  Derived: * (glob)
