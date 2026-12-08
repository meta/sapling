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

Create two commits, with bookmarks named like commit hashes: one names B's
hash, the other a hash that does not exist
  $ testtool_drawdag --print-hg-hashes -R repo --derive-all --no-default-files <<EOF
  > A-B
  > # modify: A "a" "file_content"
  > # modify: B "b" "file_content"
  > # bookmark: B main
  > # bookmark: A ffff775176ed42b1458a6281db4a0ccf4d9f287a
  > # bookmark: A 08c3b3bd5982552ae16fe66c208e885d1841fa0c
  > # author_date: A "1970-01-01T00:00:00+00:00"
  > # author_date: B "1970-01-01T00:00:00+00:00"
  > # author: A "test"
  > # author: B "test"
  > # message: A "a"
  > # message: B "a"
  > EOF
  A=63854830c9a9dc28e88ff155f2cb8bfebe6e8df0
  B=08c3b3bd5982552ae16fe66c208e885d1841fa0c

  $ monolode start slapi
  slapi server is up at * (pid *) (glob)
  $ sl clone -q mono:repo client
  $ cd client

A command that looks a key up on the server and prints the commit it names
  $ cat >> $TESTTMP/lookup.py <<EOF
  > from sapling import registrar
  > from sapling.node import hex
  > cmdtable = {}
  > command = registrar.command(cmdtable)
  > @command('lookup', [], ('key'))
  > def _lookup(ui, repo, key, **opts):
  >     with repo.connectionpool.get(ui.config("paths", "default")) as conn:
  >         ui.write("%s\n" % hex(conn.peer.lookup(key)))
  > EOF

Lookup non-existent hash
  $ sl --config extensions.lookup=$TESTTMP/lookup.py lookup fffffffffffff6c66edf28380101a92122cbea50
  abort: fffffffffffff6c66edf28380101a92122cbea50 not found!
  [255]

Lookup existing hash
  $ sl --config extensions.lookup=$TESTTMP/lookup.py lookup $A
  63854830c9a9dc28e88ff155f2cb8bfebe6e8df0

Lookup non-existent bookmark
  $ sl --config extensions.lookup=$TESTTMP/lookup.py lookup fake
  abort: fake not found!
  [255]

Lookup existing bookmark
  $ sl --config extensions.lookup=$TESTTMP/lookup.py lookup main
  08c3b3bd5982552ae16fe66c208e885d1841fa0c

Lookup a bookmark name that is also a commit hash: the commit wins
  $ sl --config extensions.lookup=$TESTTMP/lookup.py lookup $B
  08c3b3bd5982552ae16fe66c208e885d1841fa0c

Lookup a bookmark name that looks like a hash of no commit: the bookmark's commit
  $ sl --config extensions.lookup=$TESTTMP/lookup.py lookup ffff775176ed42b1458a6281db4a0ccf4d9f287a
  63854830c9a9dc28e88ff155f2cb8bfebe6e8df0
