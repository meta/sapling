# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible

Tests whether we can init a new repo and push/pull to Mononoke. That validates
that we can provision new repositories without extra work.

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

Clone the new repo
  $ sl clone -q mono:repo repo-clone
  $ cd repo-clone

Push to a new bookmark
  $ echo withbook > withbook && sl addremove && sl ci -m withbook
  adding withbook
  $ sl push --to withbook --create
  pushing rev cdbb2b8b2cf1 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark withbook
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  creating remote bookmark withbook
  $ sl book --remote
     remote/main                      20ca2a4749a439b459125ef0f6a4f26e88ee7538
     remote/withbook                  cdbb2b8b2cf1612cd6a1271c96a7a89d98b36dd4
