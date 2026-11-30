#require no-eden

Bisect for a fix in a sparse checkout. B changes only an excluded file;
C is the first commit where included.txt is fixed.

  $ enable sparse
  $ newclientrepo
  $ drawdag <<'EOS'
  > C  # C/included.txt = fixed\n
  > |
  > B  # B/excluded.txt = new\n
  > |
  > A  # A/included.txt = broken\n
  >    # A/excluded.txt = old\n
  >    # A/profile.sparse = [include]\nincluded.txt\n
  >    # drawdag.defaultfiles=false
  > EOS
  $ sl log -G -T '{node|short} {desc}\n'
  o  4e1e214f690f C
  │
  o  c29f70148b24 B
  │
  o  82f967ae76f2 A
  $ sl goto -q "$C"
  $ sl sparse enable profile.sparse
  $ ls
  included.txt
  $ sl cat -r "$B" included.txt
  broken
  $ sl cat -r "$C" included.txt
  fixed

  $ sl bisect --bad "$A"
  $ sl bisect --good "$C"
  Skipping changeset c29f70148b24 as there are no changes inside
  the sparse profile from the known good changeset 82f967ae76f2
  The first good revision is:
  commit:      c29f70148b24
  user:        test
  date:        Thu Jan 01 00:00:00 1970 +0000
  summary:     B

Disabling sparse skipping lets us test B manually.

  $ sl bisect --reset
  $ sl bisect --bad "$A"
  $ sl bisect --good "$C" --noupdate --nosparseskip
  Testing changeset c29f70148b24 (2 changesets remaining, ~1 tests)
  $ sl bisect --bad "$B" --noupdate --nosparseskip
  The first good revision is:
  commit:      4e1e214f690f
  user:        test
  date:        Thu Jan 01 00:00:00 1970 +0000
  summary:     C
