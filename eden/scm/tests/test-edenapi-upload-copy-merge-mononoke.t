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

BUG: uploading the merge to Mononoke panics on the Rust side.

  $ sl cloud upload 2>&1 | tail -1
  SystemError: Rust panic: invalid parents: non-null p2 with null p1
