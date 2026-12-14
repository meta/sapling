# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

  $ . "${TEST_FIXTURES}/library.sh"

A repo with hooks and named derived data configs, the forms that don't layer:
  $ setup_common_config
  $ register_hooks limit_filesize <(
  >   cat <<CONF
  > bypass_commit_string="@allow-large-files"
  > config_int_lists={filesize_limits_values=[10]}
  > config_string_lists={filesize_limits_regexes=[".*"]}
  > CONF
  > )
  $ CONFIG="$TESTTMP/mononoke-config/repos/repo/server.toml"

The converted spec loads an equivalent config:
  $ mononoke_admin_with --deployment test config convert --repo repo --json > "$TESTTMP/converted.json"
  $ jq -c '{converted, problems}' "$TESTTMP/converted.json"
  {"converted":["spec hooks","spec derived data (beside its named configs)"],"problems":[]}

The hook becomes a definition with JSON options and a bypass condition, and the
bookmark entry a rule:
  $ jq -S '.spec.repo_config | {hook_definitions, bookmark_rules}' "$TESTTMP/converted.json"
  {
    "bookmark_rules": {
      "master_bookmark": {
        "hooks": {
          "limit_filesize": true
        },
        "includes": [
          {
            "name": "master_bookmark"
          }
        ]
      }
    },
    "hook_definitions": {
      "limit_filesize": {
        "bypasses": [
          {
            "actor": 2,
            "commit_message": "@allow-large-files"
          }
        ],
        "options_json": "{\"limits\":[{\"path_regex\":\".*\",\"max_bytes\":10}]}"
      }
    }
  }

The enabled types become ENABLED (8), except git delta manifests v2, which is
not read, at DERIVED (5). Each git delta manifest regeneration gets the test
harness's small formats, which differ from Mononoke's defaults:
  $ jq -c '.spec.repo_config.derived_data_config.types | {unodes, git_delta_manifests_v2, git_delta_manifests_v3}' "$TESTTMP/converted.json"
  {"unodes":{"regenerations":{"r1":{"state":8}}},"git_delta_manifests_v2":{"regenerations":{"r1":{"git_delta_manifest_v2_config":{"delta_chunk_size":1000,"max_inlined_delta_size":20,"max_inlined_object_size":20},"state":8}}},"git_delta_manifests_v3":{"regenerations":{"r1":{"git_delta_manifest_v3_config":{"delta_chunk_size":1000,"entry_chunk_size":1000,"max_inlined_delta_size":20,"max_inlined_object_size":20},"state":8}}}}

The named configs stay, the enabled one still the repo's, until a knob moves the
repo to `_default`. Once every repo has moved, --drop-named-configs drops them:
  $ jq -c '.spec.repo_config.derived_data_config | {enabled_config_name, named: (.available_configs | keys)}' "$TESTTMP/converted.json"
  {"enabled_config_name":"default","named":["default"]}
  $ mononoke_admin_with --deployment test config convert --repo repo --drop-named-configs --json | jq -c '{converted, problems, named: .spec.repo_config.derived_data_config.available_configs}'
  {"converted":["spec hooks","spec derived data"],"problems":[],"named":null}

With --per-service, each service of the deployment is checked instead of each
tier:
  $ mononoke_admin_with --deployment test config convert --repo repo --per-service --json | jq -c '{converted, problems}'
  {"converted":["spec hooks","spec derived data (beside its named configs)"],"problems":[]}

A tier override for a tier that no service of the deployment uses can't be
folded into per-service settings:
  $ cat >> "$TESTTMP/mononoke-config/repo_definitions/repo/server.toml" <<CONF
  > [tier_overrides.elsewhere]
  > CONF
  $ mononoke_admin_with --deployment test config convert --repo repo --per-service
  repo: not converted (tier elsewhere has an override but no service in the deployment that serves the repo)
  Converted 0 specs; 0 had nothing to convert; 1 not converted
