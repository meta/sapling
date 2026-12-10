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

# Setup a git repo: commit1 carries an annotated tag; commit2 is a later commit
# we will (wrongly) point the tag bookmark at to simulate the S687348 divergence.
  $ GIT_REPO_ORIGIN="$TESTTMP/origin/repo-git"
  $ git init -q "$GIT_REPO_ORIGIN"
  $ cd "$GIT_REPO_ORIGIN"
  $ echo "this is file1" > file1
  $ git add file1
  $ git commit -qam "Add file1"
  $ git tag -a -m "annotated tag" first_tag
  $ echo "this is file2" > file2
  $ git add file2
  $ git commit -qam "Add file2"
  $ C1=$(git rev-parse first_tag^{})
  $ C2=$(git rev-parse HEAD)
  $ cd "$TESTTMP"
  $ gitimport -R repo --log-level WARN "$GIT_REPO_ORIGIN" --generate-bookmarks full-repo

# The bonsai the tags/first_tag bookmark points at
  >>> import sqlite3
  >>> db = sqlite3.connect(getenv("MONOLODE_DIR") + "/data/sqlite/sqlite_dbs")
  >>> def bookmark(): return db.execute("SELECT hex(changeset_id) FROM bookmarks WHERE name = CAST('tags/first_tag' AS BLOB)").fetchone()[0]
  >>> tag_target = bookmark()

# Healthy state: the tags/first_tag bookmark points at the annotated tag's
# target, so reconcile finds nothing to do.
  $ admin git-tag-mapping -R repo reconcile
  No diverged bonsai_tag_mapping rows found.

# Introduce a divergence: move the bookmark to C2 while leaving the annotated tag
# object (and its bonsai_tag_mapping row) pointing at C1.
  $ admin bookmarks -R repo set tags/first_tag git=$C2 > /dev/null
  >>> diverged = bookmark()
  >>> diverged != tag_target
  True

# Dry-run reports the recovery move (bookmark C2 -> C1) and changes nothing.
  $ admin git-tag-mapping -R repo reconcile > dryrun.out 2>&1
  $ grep -q "move bookmark $C2 -> $C1" dryrun.out && echo "dry-run reports move C2 -> C1"
  dry-run reports move C2 -> C1
  $ grep -q "dry-run" dryrun.out && echo "did not apply"
  did not apply
  >>> bookmark() == diverged
  True

# --apply requires an explicit target: a divergence is indistinguishable from a
# genuine annotated->lightweight conversion (S520024), so bare --apply is refused
# to avoid blindly reverting one.
  $ admin git-tag-mapping -R repo reconcile --apply
  DIVERGED tags/first_tag: move bookmark * -> * (glob)
  Error: --apply requires an explicit target: pass --tag <names> (the confirmed diverged tags from the dry-run output) or --all to act on every diverged tag.
  [1]
  >>> bookmark() == diverged
  True

# Apply with an explicit --tag: the bookmark is moved back to the annotated tag's
# target (C1), recovering the annotated tag rather than downgrading it to a
# lightweight tag.
  $ admin git-tag-mapping -R repo reconcile --apply --tag tags/first_tag
  DIVERGED tags/first_tag: move bookmark * -> * (glob)
  Recovered 1 annotated tag(s) by moving the bookmark to the tag target.
  >>> bookmark() == tag_target
  True

# The tag is still annotated: its bonsai_tag_mapping row is preserved.
  >>> [name.decode() for (name,) in db.execute("SELECT tag_name FROM bonsai_tag_mapping")]
  ['tags/first_tag']

# reconcile is a no-op again once everything is consistent.
  $ admin git-tag-mapping -R repo reconcile
  No diverged bonsai_tag_mapping rows found.
