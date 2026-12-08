# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible
#inprocess-hg-incompatible

Set up a local deployment with one repo.
  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo repo --hg
  created repo repo (id 1)

  $ testtool_drawdag -R repo --print-hg-hashes << EOF
  > A-B
  > # bookmark: B main
  > EOF
  A=20ca2a4749a439b459125ef0f6a4f26e88ee7538
  B=80521a640a0c8f51dcc128c2658b224d595840ac

  $ monolode start slapi
  slapi server is up at * (pid *) (glob)
  $ SLAPI_PORT="$(monolode port slapi)"

  $ sl clone -q mono:repo client
  $ cd client

Remove edenapi.url, so the SLAPI server comes from the mono: path.
  $ setconfig edenapi.url=
  $ sl log -r main -T '{node}\n'
  80521a640a0c8f51dcc128c2658b224d595840ac

The repo's client uses https://host:port/slapi/, and the repo name Sapling derives
from the path.
  $ sl debugapi -e url
  "https://localhost:$LOCAL_PORT/slapi/"
  $ sl debugapi -e bookmarks -i '["main"]'
  {"main": "80521a640a0c8f51dcc128c2658b224d595840ac"}

So does a client built for a path given on the command line.
  $ sl debugapi monolode:repo -e url
  "https://localhost:$LOCAL_PORT/slapi/"
  $ sl debugapi monolode:repo -e bookmarks -i '["main"]'
  {"main": "80521a640a0c8f51dcc128c2658b224d595840ac"}

Pull works with no edenapi.url.
  $ sl pull -q
  $ sl log -r main -T '{node}\n'
  80521a640a0c8f51dcc128c2658b224d595840ac

An explicit edenapi.url wins over the path. The slapi.url_host_mismatch
counter records when it names a different server, and both URLs are logged.
  $ sl debugapi -e url --config edenapi.url=https://localhost:$SLAPI_PORT/edenapi/ --config devel.print-metrics=slapi.
  "https://localhost:$LOCAL_PORT/edenapi/"
  $ sl debugapi -e url --config edenapi.url=https://other.example.com/edenapi/ --config devel.print-metrics=slapi.
  "https://other.example.com/edenapi/"
  slapi.url_host_mismatch: 1
  $ SCM_SAMPLING_FILEPATH=$TESTTMP/sampling sl debugapi -e url --config edenapi.url=https://other.example.com/edenapi/ --config sampling.key.mononoke_info=mononoke_info
  "https://other.example.com/edenapi/"
  $ sed 's/\x00/\n/g' $TESTTMP/sampling | grep '"category":"mononoke_info"'
  {"category":"mononoke_info","data":{"slapi_url_from_path":"https://localhost:$LOCAL_PORT/slapi/","slapi_url_from_config":"https://other.example.com/edenapi/"}}

experimental.slapi-url-from-path=false turns the derivation off. Without
edenapi.url the repo then has no SLAPI client, which its lazy commit graph needs.
  $ sl debugshell -c 'ui.write("%s\n" % (repo.nullableedenapi is None))'
  False
  $ sl debugshell -c 'ui.write("%s\n" % (repo.nullableedenapi is None))' --config experimental.slapi-url-from-path=false
  abort: When constructing alloc::boxed::Box<dyn commits_trait::DagCommits + core::marker::Send> from dyn storemodel::StoreInfo, after being ignored by ["10-git-commits"], "20-hgcommits" reported error
  
  Caused by:
      The commit graph requires a remote peer but the repo does not have one.
  [255]

With an [auth] group only for mononoke:// URLs, no group matches the derived
https URL. The client then uses the path's group, so it still sends the client
certificate.
  $ setconfig 'auth.mononoke.prefix=mononoke://*'
  $ sl debugapi -e bookmarks -i '["main"]'
  {"main": "80521a640a0c8f51dcc128c2658b224d595840ac"}
  $ sl debugapi monolode:repo -e bookmarks -i '["main"]'
  {"main": "80521a640a0c8f51dcc128c2658b224d595840ac"}

An explicit edenapi.url for the same server is not derived from the path, so
it gets no certificate.
  $ sl debugapi -e bookmarks -i '["main"]' --config edenapi.url=https://localhost:$SLAPI_PORT/slapi/ > /dev/null 2>&1
  [255]
