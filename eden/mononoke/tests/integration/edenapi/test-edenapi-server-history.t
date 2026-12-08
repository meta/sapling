# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible

Set up a local deployment with one repo.
  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo repo --hg
  created repo repo (id 1)
  $ monolode config set -R repo repo_config.pushrebase.rewritedates=false
  set repo_config.pushrebase.rewritedates in the RepoSpec for repo

Create initial commit with testtool
  $ testtool_drawdag -R repo << EOF
  > base
  > # bookmark: base main
  > EOF
  base=074a5046bf0469383c1f7def0995372b9928e61ac54c0e2b4806b2cdf6d565d5

Start up SaplingRemoteAPI server.
  $ monolode start slapi
  slapi server is up at * (pid *) (glob)

Create commits using hg and push to Mononoke
  $ sl clone mono:repo client -q
  $ cd client

Populate test repo
  $ echo "test content" > test.txt
  $ sl commit -Aqm "add test.txt"
  $ sl cp test.txt copy.txt
  $ sl commit -Aqm "copy test.txt to copy.txt"
  $ echo "line 2" >> test.txt
  $ echo "line 2" >> copy.txt
  $ sl commit -qm "add line 2 to test files"
  $ echo "line 3" >> test.txt
  $ echo "line 3" >> copy.txt
  $ sl commit -qm "add line 3 to test files"

Push commits to Mononoke
  $ sl push -r . --to main -q

Get filenodes for API request
  $ TEST_FILENODE=$(sl manifest --debug | grep test.txt | sed 's/ .*//')
  $ COPY_FILENODE=$(sl manifest --debug | grep copy.txt | sed 's/ .*//')

Create and send a history request.
  $ cat > req << EOF
  > [
  >     ("test.txt", "$TEST_FILENODE"),
  >     ("copy.txt", "$COPY_FILENODE")
  > ]
  > EOF

  $ admin derived-data -R repo derive -T filenodes -B main
  $ sl debugapi -e history -f req --sort
  [{"key": {"node": bin("17b8d4e3bafd4ec4812ad7c930aace9bf07ab033"),
            "path": "copy.txt"},
    "nodeinfo": {"parents": [{"node": bin("186cafa3319c24956783383dc44c5cbc68c5a0ca"),
                              "path": "test.txt"},
                             {"node": bin("0000000000000000000000000000000000000000"),
                              "path": ""}],
                 "linknode": bin("a9768708b6fdae9405c0779d5382c9588d09fb38")}},
   {"key": {"node": bin("e0d03db4d722c6162e53f28e4c5b5e7adf12d18c"),
            "path": "copy.txt"},
    "nodeinfo": {"parents": [{"node": bin("672343a6daad357b926cd84a5a44a011ad029e5f"),
                              "path": "copy.txt"},
                             {"node": bin("0000000000000000000000000000000000000000"),
                              "path": ""}],
                 "linknode": bin("97398ef1207f6d41725f8bf29b17e46c42049e7f")}},
   {"key": {"node": bin("672343a6daad357b926cd84a5a44a011ad029e5f"),
            "path": "copy.txt"},
    "nodeinfo": {"parents": [{"node": bin("17b8d4e3bafd4ec4812ad7c930aace9bf07ab033"),
                              "path": "copy.txt"},
                             {"node": bin("0000000000000000000000000000000000000000"),
                              "path": ""}],
                 "linknode": bin("7dab96342981afff2b2f6db670b1e4d60ef22540")}},
   {"key": {"node": bin("b6fe30270546463f3630fd41fec2cd113e7a8acf"),
            "path": "test.txt"},
    "nodeinfo": {"parents": [{"node": bin("186cafa3319c24956783383dc44c5cbc68c5a0ca"),
                              "path": "test.txt"},
                             {"node": bin("0000000000000000000000000000000000000000"),
                              "path": ""}],
                 "linknode": bin("7dab96342981afff2b2f6db670b1e4d60ef22540")}},
   {"key": {"node": bin("596c909aab726d7f8b3766795239cd20ede8e125"),
            "path": "test.txt"},
    "nodeinfo": {"parents": [{"node": bin("b6fe30270546463f3630fd41fec2cd113e7a8acf"),
                              "path": "test.txt"},
                             {"node": bin("0000000000000000000000000000000000000000"),
                              "path": ""}],
                 "linknode": bin("97398ef1207f6d41725f8bf29b17e46c42049e7f")}},
   {"key": {"node": bin("186cafa3319c24956783383dc44c5cbc68c5a0ca"),
            "path": "test.txt"},
    "nodeinfo": {"parents": [{"node": bin("0000000000000000000000000000000000000000"),
                              "path": ""},
                             {"node": bin("0000000000000000000000000000000000000000"),
                              "path": ""}],
                 "linknode": bin("b2b730938b82e2edcb09957d2610f1ebc77d4d43")}}]

Test querying for a non-existent key with zstd encoding.
Error is captured server-side; client receives empty response.
  $ cat > bad_req << EOF
  > [
  >     ("nonexistent.txt", "0000000000000000000000000000000000000001")
  > ]
  > EOF

  $ sl debugapi -e history -f bad_req --config edenapi.encoding=zstd
  []

Test querying where first item errors, second succeeds.
Error is captured server-side; client receives only successful items.
  $ cat > first_bad_req << EOF
  > [
  >     ("nonexistent.txt", "0000000000000000000000000000000000000001"),
  >     ("test.txt", "$TEST_FILENODE")
  > ]
  > EOF

  $ sl debugapi -e history -f first_bad_req --config edenapi.encoding=zstd --sort
  [{"key": {"node": bin("b6fe30270546463f3630fd41fec2cd113e7a8acf"),
            "path": "test.txt"},
    "nodeinfo": {"parents": [{"node": bin("186cafa3319c24956783383dc44c5cbc68c5a0ca"),
                              "path": "test.txt"},
                             {"node": bin("0000000000000000000000000000000000000000"),
                              "path": ""}],
                 "linknode": bin("7dab96342981afff2b2f6db670b1e4d60ef22540")}},
   {"key": {"node": bin("596c909aab726d7f8b3766795239cd20ede8e125"),
            "path": "test.txt"},
    "nodeinfo": {"parents": [{"node": bin("b6fe30270546463f3630fd41fec2cd113e7a8acf"),
                              "path": "test.txt"},
                             {"node": bin("0000000000000000000000000000000000000000"),
                              "path": ""}],
                 "linknode": bin("97398ef1207f6d41725f8bf29b17e46c42049e7f")}},
   {"key": {"node": bin("186cafa3319c24956783383dc44c5cbc68c5a0ca"),
            "path": "test.txt"},
    "nodeinfo": {"parents": [{"node": bin("0000000000000000000000000000000000000000"),
                              "path": ""},
                             {"node": bin("0000000000000000000000000000000000000000"),
                              "path": ""}],
                 "linknode": bin("b2b730938b82e2edcb09957d2610f1ebc77d4d43")}}]

Test querying where first item succeeds, second errors.
Error is captured server-side; client receives only successful items.
  $ cat > second_bad_req << EOF
  > [
  >     ("test.txt", "$TEST_FILENODE"),
  >     ("nonexistent.txt", "0000000000000000000000000000000000000001")
  > ]
  > EOF

  $ sl debugapi -e history -f second_bad_req --config edenapi.encoding=zstd --sort
  [{"key": {"node": bin("b6fe30270546463f3630fd41fec2cd113e7a8acf"),
            "path": "test.txt"},
    "nodeinfo": {"parents": [{"node": bin("186cafa3319c24956783383dc44c5cbc68c5a0ca"),
                              "path": "test.txt"},
                             {"node": bin("0000000000000000000000000000000000000000"),
                              "path": ""}],
                 "linknode": bin("7dab96342981afff2b2f6db670b1e4d60ef22540")}},
   {"key": {"node": bin("596c909aab726d7f8b3766795239cd20ede8e125"),
            "path": "test.txt"},
    "nodeinfo": {"parents": [{"node": bin("b6fe30270546463f3630fd41fec2cd113e7a8acf"),
                              "path": "test.txt"},
                             {"node": bin("0000000000000000000000000000000000000000"),
                              "path": ""}],
                 "linknode": bin("97398ef1207f6d41725f8bf29b17e46c42049e7f")}},
   {"key": {"node": bin("186cafa3319c24956783383dc44c5cbc68c5a0ca"),
            "path": "test.txt"},
    "nodeinfo": {"parents": [{"node": bin("0000000000000000000000000000000000000000"),
                              "path": ""},
                             {"node": bin("0000000000000000000000000000000000000000"),
                              "path": ""}],
                 "linknode": bin("b2b730938b82e2edcb09957d2610f1ebc77d4d43")}}]
