#require no-eden no-mononoke

The infinitepush test server below is a plain Sapling repository behind the
dummy ssh wrapper; the Mononoke variant of the test suite cannot set it up.

  $ enable amend
  $ setconfig infinitepushbackup.hostname=testhost

  $ . "$RUNTESTDIR/library.sh"
  $ . "$RUNTESTDIR/infinitepush/library.sh"
  $ setupcommon

Setup server
  $ newserver repo
  $ setupserver
  $ cd ..

  $ sl clone ssh://user@dummy/repo client -q
  $ cd client

Rename a file on one side of a merge and modify it on the other side. The
merge commit records the copy, so the filelog revision of "b" has parents
(null, <b in the renaming side>): localrepo._filecommit sets p1 to null for a
copy and keeps the other parent in p2. The filenode hash sorts the parents, so
the same hash results from (p1, p2) and (p2, p1).

  $ echo a > a
  $ sl ci -Aqm A
  $ sl mv a b
  $ sl ci -qm B
  $ sl up -q 'desc(A)'
  $ echo a2 >> a
  $ sl ci -qm C
  $ sl merge -q 'desc(B)'
  $ sl ci -m M

  $ sl debugshell -c '
  > from sapling import revlog
  > from sapling.node import nullid
  > fctx = repo["."]["b"]
  > node = fctx.filenode()
  > p1, p2 = fctx.filelog().parents(node)
  > print("p1 is null:", p1 == nullid, " p2 is null:", p2 == nullid, " renamed:", fctx.renamed() is not False)
  > text = fctx.filelog().revision(node, raw=True)
  > print("hash(p1, p2) == node:", revlog.hash(text, p1, p2) == node, " hash(p2, p1) == node:", revlog.hash(text, p2, p1) == node)
  > '
  p1 is null: True  p2 is null: False  renamed: True
  hash(p1, p2) == node: True  hash(p2, p1) == node: True

Record the keys handed to the SaplingRemoteAPI client, then forward them.
  $ cat > $TESTTMP/recordupload.py <<EOF
  > from sapling.node import hex, nullid
  > 
  > class recorder:
  >     def __init__(self, ui, edenapi):
  >         self._ui = ui
  >         self._edenapi = edenapi
  > 
  >     def __getattr__(self, name):
  >         return getattr(self._edenapi, name)
  > 
  >     def uploadfiles(self, store, keys, use_sha1):
  >         for path, node, p1, p2 in sorted(keys):
  >             show = lambda n: "null" if n == nullid else hex(n)[:12]
  >             self._ui.write(f"uploadfiles key: {path} p1={show(p1)} p2={show(p2)}\n")
  >         return self._edenapi.uploadfiles(store, keys, use_sha1)
  > 
  > def reposetup(ui, repo):
  >     repo.__dict__["edenapi"] = recorder(ui, repo.edenapi)
  > EOF
  $ setconfig extensions.recordupload=$TESTTMP/recordupload.py

The key for "b" in the merge is passed as (null, p2). The Rust side no longer
panics: it takes p2 as the only parent, which is the shape Mononoke expects for
a copied filenode (it stores the parent in the p2 slot when copy metadata is
present). test-edenapi-upload-copy-merge-mononoke.t checks the upload against
Mononoke.

The eager test server rejects every filenode that carries copy metadata (it
adds the "\1\n" frames a second time in upload_filenodes_batch), so the
request is rejected here. A plain rename fails the same way without this fix.
  $ sl cloud backup 2>&1 | grep -E '^(uploadfiles key: b |SystemError|abort|edenapi: uploaded .* file)'
  uploadfiles key: b p1=null p2=null
  uploadfiles key: b p1=null p2=37d9b5d994ea
  abort: server responded 400 Bad Request for eager://$TESTTMP/repo/upload_filenodes_batch: content hash mismatch. Headers: {}
