#require mononoke no-eden
#modern-config-incompatible

  $ newserver master_bookmark
  $ clone master_bookmark client
  $ cd client
  $ enable commitcloud

Rename a file on one side of a merge and modify it on the other side. The
merge records the copy, so the filelog revision of "b" has the parents
(null, <b in the renaming side>).

  $ echo a > a
  $ sl ci -Aqm A
  $ sl mv a b
  $ sl ci -qm B
  $ sl up -q 'desc(A)'
  $ echo a2 >> a
  $ sl ci -qm C
  $ sl merge -q 'desc(B)'
  $ sl ci -m M
  $ sl log -r . -T '{node|short} {file_copies}\n'
  577a57d68b33 b (a)

Upload the merge to Mononoke.

  $ sl cloud upload
  commitcloud: head '577a57d68b33' hasn't been uploaded yet
  edenapi: queue 4 commits for upload
  edenapi: queue 4 files for upload
  edenapi: uploaded 4 files
  edenapi: queue 4 trees for upload
  edenapi: uploaded 4 trees
  edenapi: uploaded 4 changesets

A fresh clone gets the same commit, with the content and the copy of "b".

  $ cd ..
  $ clone master_bookmark client2
  $ cd client2
  $ sl pull -r 577a57d68b33
  pulling from mononoke://$LOCALIP:$LOCAL_PORT/master_bookmark
  $ sl log -r 577a57d68b33 -T '{node|short} {file_copies}\n'
  577a57d68b33 b (a)
  $ sl cat -r 577a57d68b33 b
  a
  a2

The server gives the copy source and the other parent as the parents of "b".

  $ sl manifest --debug -r 577a57d68b33
  e46d763cfd31b9d09092893fd185c16542efd898 644   b
  $ sl debugapi -e history -i '[("b", "e46d763cfd31b9d09092893fd185c16542efd898")]'
  [{"key": {"node": bin("e46d763cfd31b9d09092893fd185c16542efd898"),
            "path": "b"},
    "nodeinfo": {"parents": [{"node": bin("a6fa03f9bf64401ad3d1ff52ddfbc3eeb3c0428d"),
                              "path": "a"},
                             {"node": bin("37d9b5d994eab34eda9c16b195ace52c7b129980"),
                              "path": "b"}],
                 "linknode": bin("0000000000000000000000000000000000000000")}},
   {"key": {"node": bin("37d9b5d994eab34eda9c16b195ace52c7b129980"),
            "path": "b"},
    "nodeinfo": {"parents": [{"node": bin("b789fdd96dc2f3bd229c1dd8eedf0fc60e2b68e3"),
                              "path": "a"},
                             {"node": bin("0000000000000000000000000000000000000000"),
                              "path": ""}],
                 "linknode": bin("0000000000000000000000000000000000000000")}}]
