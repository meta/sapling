# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#require jq
#debugruntest-compatible

A plain `sl clone mono:<repo>` reaches the deployment's SLAPI server, and the
clone keeps working when a restart has to move the server to a new port.

  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo repo --hg
  created repo repo (id 1)
  $ testtool_drawdag -R repo <<EOF
  > A
  > # bookmark: A main
  > EOF
  A=aa53d24251ff3f54b1b2c29ae02826701b2abeb0079f1bb13b8434b54cd87675
  $ monolode start slapi
  slapi server is up at * (pid *) (glob)
  $ sl clone -q mono:repo client
  $ sl -R client paths
  default = mono:repo

Forget SLAPI's port, so that its restart picks a new one, as when the old port
has been taken:

  $ OLD_PORT="$(monolode port slapi)"
  $ monolode stop slapi
  slapi server stopped
  $ jq 'del(.ports.slapi)' deployment/monolode.json > state.json
  $ mv state.json deployment/monolode.json
  $ monolode start slapi
  slapi server is up at * (pid *) (glob)
  $ test "$(monolode port slapi)" != "$OLD_PORT" && echo moved
  moved

The clone pushes and pulls through the new port:

  $ cd client
  $ echo b > b
  $ sl commit -qAm B
  $ sl push -q --to main
  $ sl pull -q
  $ sl log -r main -T '{desc}\n'
  B
