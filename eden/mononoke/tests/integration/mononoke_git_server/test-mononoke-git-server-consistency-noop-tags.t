# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible
#require git

  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo repo --git
  created repo repo (id 1)
  $ monolode knobs set scm/mononoke:git_atomic_tag_mapping true
  set scm/mononoke:git_atomic_tag_mapping (bools)

# Import a lightweight tag
  $ GIT_REPO_ORIGIN="$TESTTMP/origin/repo-git"
  $ git init -q "$GIT_REPO_ORIGIN"
  $ cd "$GIT_REPO_ORIGIN"
  $ echo content > file
  $ git add file
  $ git commit -qm initial
  $ git tag retyped
  $ cd "$TESTTMP"
  $ gitimport -R repo --log-level WARN "$GIT_REPO_ORIGIN" --generate-bookmarks full-repo
  $ monolode start git
  git server is up at * (pid *) (glob)
  $ monolode clone repo client 2>/dev/null
  $ cd client

# Bound requests to the local test server if the non-yielding wait regresses.
  $ git config http.lowSpeedLimit 1
  $ git config http.lowSpeedTime 60
  $ git config http.extraHeader 'x-git-read-after-write-consistency: 1'

# The tag's bookmark, its mapping row (none: it is lightweight) and what the
# server advertises
  >>> import sqlite3
  >>> db = sqlite3.connect(getenv("MONOLODE_DIR") + "/data/sqlite/sqlite_dbs")
  >>> def bookmark(): return db.execute("SELECT hex(changeset_id) FROM bookmarks WHERE name = CAST('tags/retyped' AS BLOB)").fetchone()[0]
  >>> def mapping(): return [hash.lower() for (hash,) in db.execute("SELECT hex(tag_hash) FROM bonsai_tag_mapping WHERE tag_name = CAST('tags/retyped' AS BLOB)")]
  >>> original_bonsai = bookmark()
  >>> mapping()
  []
  $ git rev-parse refs/tags/retyped
  ea20017e0c798d15a6c859f493ec1485160a6f9f
  $ git ls-remote --refs origin refs/tags/retyped
  ea20017e0c798d15a6c859f493ec1485160a6f9f	refs/tags/retyped

# Lightweight -> annotated at the same commit is a Bonsai no-op, but native Git
# sends the changed tag OID. The direct mapping write must complete before success.
# The reverse conversion is omitted: write advertisement peels tags, so Git elides it.
  $ git tag -f -a -m 'annotated tag' retyped HEAD >/dev/null
  $ git push -q --force origin refs/tags/retyped 2>/dev/null
  $ git rev-parse refs/tags/retyped
  d7fb62909e49f82a173d2b8ac5672ec6eaaaca00
  >>> mapping()
  ['d7fb62909e49f82a173d2b8ac5672ec6eaaaca00']
  >>> bookmark() == original_bonsai
  True
  $ git ls-remote --refs origin refs/tags/retyped
  d7fb62909e49f82a173d2b8ac5672ec6eaaaca00	refs/tags/retyped

# Replacing only an annotation is also a Bonsai no-op, not a Git OID no-op.
  $ git tag -f -a -m 'replacement annotation' retyped HEAD >/dev/null
  $ git push -q --force origin refs/tags/retyped 2>/dev/null
  $ git rev-parse refs/tags/retyped
  28930b16a81c24f562a500740af1214f18765cca
  >>> mapping()
  ['28930b16a81c24f562a500740af1214f18765cca']
  >>> bookmark() == original_bonsai
  True
  $ git ls-remote --refs origin refs/tags/retyped
  28930b16a81c24f562a500740af1214f18765cca	refs/tags/retyped
