# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

# A server that serves only some of its tier's repos (--filter-repos) never
# loads the others, including when config reconciliation runs: they are not
# in its manifest.

  $ . "${TEST_FIXTURES}/library.sh"
  $ setup_common_config
  $ setup_configerator_configs
  $ REPOID=1 setup_mononoke_repo_config "unloaded_repo"
  $ merge_just_knobs <<EOF
  > {"bools": {"scm/mononoke:use_config_reconcile": true}}
  > EOF
  $ start_and_wait_for_mononoke_server --filter-repos "^repo$"

The first reconcile pass checks the repo startup loaded, and finds it unchanged:
  $ for _ in $(seq 1 60); do grep -q "reconcile:" "$TESTTMP/mononoke.out" && break; sleep 1; done

Change the served repo's config, so that a reconcile pass rebuilds it:
  $ sed -i '1i phabricator_callsign="REPO"' "$TESTTMP/mononoke-config/repos/repo/server.toml"
  $ render_mononoke_config
  $ force_update_configerator
  $ for _ in $(seq 1 60); do grep -q "reconcile: .*rebuilt=1" "$TESTTMP/mononoke.out" && break; sleep 1; done

Every pass so far, the first included, built nothing new:
  $ grep "reconcile:" "$TESTTMP/mononoke.out"
  [DEBUG] reconcile: no changes applied (unchanged=1 deferred=0)
  [INFO] reconcile: built=0 rebuilt=1 unchanged=0 dropped=0 failed=0 deferred=0

  $ sslcurlas client0 -s -w '\nHTTP %{http_code}\n' "https://localhost:$MONONOKE_SOCKET/edenapi/unloaded_repo/capabilities"
  {"message":"Repository does not exist: unloaded_repo","request_id":"*"} (glob)
  HTTP 404
