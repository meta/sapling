# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible

  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo repo --git
  created repo repo (id 1)
  $ monolode knobs set scm/mononoke:git_server_shutdown_grace_period_secs 20
  set scm/mononoke:git_server_shutdown_grace_period_secs (ints)
  $ monolode start git
  git server is up at * (pid *) (glob)
  $ GIT_PORT="$(monolode port git)"
  $ sslcurlas client0 -s "https://localhost:$GIT_PORT/health_check"
  I_AM_ALIVE

# Stopping the server while a slow health check is in flight waits for it to
# finish
  $ sslcurlas client0 -s -H 'x-fb-healthcheck-wait-time-seconds: 10' "https://localhost:$GIT_PORT/health_check" &
  $ sleep 1
  $ monolode stop git
  git server stopped
  $ wait
  I_AM_ALIVE
  $ monolode logs git | grep -E "(in flight)|(Shutting down)"
  * Still 1 requests in flight. Waiting (grace period: 20s) (glob)
  * Still 1 requests in flight. Waiting (grace period: 20s) (glob)
  * No requests still in flight! (glob)
  * Shutting down... (glob)
