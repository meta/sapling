# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible

  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo repo --hg
  created repo repo (id 1)

  $ monolode start slapi
  slapi server is up at * (pid *) (glob)

  $ sl clone -q mono:repo repo
  $ cd repo

A suffix query for a commit the server does not have (the empty clone is on
the null commit) fails:
  $ sl debugapi -e suffix_query -i "{'Hg': '$(sl whereami)'}" -i "['.txt']" -i None
  abort: server responded 400 Bad Request for https://localhost:*/edenapi/repo/suffix_query: {"message":"CommitId not found: *","request_id":"*"}. Headers: { (glob)
      "x-request-id": "*", (glob)
      "content-type": "application/json",
      "x-load": "1",
      "server": "edenapi_server",
      "x-mononoke-host": * (glob)
      "date": * (glob)
      "content-length": "*", (glob)
  }
  [255]
API works:
  $ touch tmp.txt
  $ mkdir src
  $ touch src/rust.rs
  $ sl add tmp.txt
  $ sl add src/rust.rs
  $ sl commit -m "jkter"
  $ sl push -q --to master --create
  $ sl debugapi -e suffix_query -i "{'Hg': '$(sl whereami)'}" -i "['.txt']" -i None
  [{"file_path": "tmp.txt"}]
  $ sl debugapi -e suffix_query -i "{'Hg': '$(sl whereami)'}" -i "['.rs']" -i None
  [{"file_path": "src/rust.rs"}]
  $ sl debugapi -e suffix_query -i "{'Hg': '$(sl whereami)'}" -i "['.cpp']" -i None
  []
  $ touch src/nested.txt
  $ sl add src/nested.txt
  $ sl commit -m "mint"
  $ sl push -q --to master
  $ sl debugapi -e suffix_query -i "{'Hg': '$(sl whereami)'}" -i "['.txt']" -i "['src']"
  [{"file_path": "src/nested.txt"}]
