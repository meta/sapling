# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible
#require jq

# The flamegraph endpoint for memory profiling

  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo repo --git
  created repo repo (id 1)

# Start the git server with jemalloc profiling enabled
  $ MALLOC_CONF=prof:true,prof_active:true monolode start git
  git server is up at * (pid *) (glob)
  $ GIT_PORT="$(monolode port git)"

# Only members of the SCM_PERF_ANALYSIS group may fetch it
  $ sslcurlas client0 -s -o /dev/null -w "%{http_code}" "https://localhost:$GIT_PORT/flamegraph"
  403 (no-eol)
  $ jq '.groups.SCM_PERF_ANALYSIS = .repos.default.actions.read' "$MONOLODE_DIR/acls.json" > acls.json
  $ mv acls.json "$MONOLODE_DIR/acls.json"
  $ monolode debug reload acls
  git: reloaded acls

# Then the endpoint returns an SVG
  $ sslcurlas client0 -s -o "$TESTTMP/flamegraph.svg" -w "%{http_code}" "https://localhost:$GIT_PORT/flamegraph"
  200 (no-eol)
  >>> open(getenv("TESTTMP") + "/flamegraph.svg").read().startswith('<?xml version="1.0" standalone="no"?><!DOCTYPE svg')
  True
  $ grep -q "<svg" "$TESTTMP/flamegraph.svg" && echo "SVG element found"
  SVG element found

# The server is still healthy
  $ sslcurlas client0 -s "https://localhost:$GIT_PORT/health_check"
  I_AM_ALIVE
