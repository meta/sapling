# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible

Shallow subtree copies (the "copies" key in the subtree extra) are rejected at
upload time.

  $ setconfig subtree.use-prod-subtree-key=True
  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo repo --hg
  created repo repo (id 1)

  $ testtool_drawdag -R repo --derive-all --no-default-files << EOF
  > A-B
  > # modify: A foo/file1 "aaa\n"
  > # modify: B foo/file1 "bbb\n"
  > # bookmark: B main
  > EOF
  A=* (glob)
  B=* (glob)

  $ monolode start slapi
  slapi server is up at * (pid *) (glob)
  $ sl clone -q mono:repo repo
  $ cd repo

Create a commit with shallow copy metadata, copying foo from A to bar. The
client can no longer create these, so write the metadata directly.
  $ mkdir bar
  $ echo aaa > bar/file1
  $ sl add -q bar/file1
  $ export A_HG=$(sl log -r 'main^' -T '{node}')
  $ sl dbsh << 'EOS'
  > import json, os
  > metadata = [{"copies": [{"from_commit": os.environ["A_HG"], "from_path": "foo", "to_path": "bar"}], "v": 1}]
  > repo.commit("shallow copy", extra={"subtree": json.dumps(metadata, separators=(",", ":"))})
  > EOS
  $ sl log -r . -T '{extras % "{extra}\n"}'
  branch=default
  subtree=[{"copies":[{"from_commit":"*","from_path":"foo","to_path":"bar"}],"v":1}] (glob)

The upload is rejected with a 400 error.
  $ sl push -r . --to main 2>&1 | grep abort
  abort: server responded 400 Bad Request for https://localhost:$LOCAL_PORT/edenapi/repo/upload/changesets: {"message":"invalid changeset upload: invalid request: Changeset * contains shallow subtree copies, which are not supported: use a deep subtree copy instead","request_id":"*"}. Headers: { (glob)

Deep subtree copies are unaffected.
  $ sl goto -q main
  $ sl subtree copy -r .^ --from-path foo --to-path baz
  copying foo to baz
  $ sl push -q -r . --to main
