# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible

An invalid prefix in a suffix query ('..' is not a valid repo path) is a
client error: the server answers 400 Bad Request instead of panicking.

  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo repo --hg
  created repo repo (id 1)

  $ testtool_drawdag -R repo --print-hg-hashes --no-default-files << EOF
  > A
  > # modify: A "foo.txt" "one\n"
  > # bookmark: A main
  > EOF
  A=b0ea0bef100e4fc785e028489e8624b3769b777b
  $ monolode start slapi
  slapi server is up at * (pid *) (glob)

  $ sl clone -q mono:repo repo
  $ cd repo
  $ sl up -q "$A"

A valid query works:
  $ sl debugapi -e suffix_query -i "{'Hg': '$(sl whereami)'}" -i "['.txt']" -i None
  [{"file_path": "foo.txt"}]

An invalid prefix is rejected with 400:
  $ sl debugapi -e suffix_query -i "{'Hg': '$(sl whereami)'}" -i "['.txt']" -i "['..']"
  abort: server responded 400 Bad Request for https://localhost:*/edenapi/repo/suffix_query: {"message":"*","request_id":"*"}. Headers: { (glob)
      "x-request-id": "*", (glob)
      "content-type": "application/json",
      "x-load": "1",
      "server": "edenapi_server",
      "x-mononoke-host": * (glob)
      "date": * (glob)
      "content-length": "*", (glob)
  }
  [255]

The server is still healthy afterwards:
  $ sl debugapi -e suffix_query -i "{'Hg': '$(sl whereami)'}" -i "['.txt']" -i None
  [{"file_path": "foo.txt"}]
