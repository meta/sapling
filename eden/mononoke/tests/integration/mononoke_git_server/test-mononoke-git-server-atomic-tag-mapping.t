# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible
#require git

With atomic tag mapping, pushes write `bonsai_tag_mapping` rows in the same
transaction as the bookmark move.

  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo repo --git
  created repo repo (id 1)
  $ monolode knobs set scm/mononoke:git_atomic_tag_mapping true
  set scm/mononoke:git_atomic_tag_mapping (bools)

# Setup git repository with an annotated tag on each of two commits
  $ GIT_REPO_ORIGIN="$TESTTMP/origin/repo-git"
  $ git init -q "$GIT_REPO_ORIGIN"
  $ cd "$GIT_REPO_ORIGIN"
  $ echo "this is file1" > file1
  $ git add file1
  $ git commit -qam "Add file1"
  $ git tag -a -m "new tag" first_tag
  $ echo "this is file2" > file2
  $ git add file2
  $ git commit -qam "Add file2"
  $ git tag -a -m "second tag" second_tag
  $ cd "$TESTTMP"
  $ gitimport -R repo --log-level WARN "$GIT_REPO_ORIGIN" --generate-bookmarks full-repo

# Both annotated tags have a bonsai_tag_mapping entry
  >>> import sqlite3
  >>> db = sqlite3.connect(getenv("MONOLODE_DIR") + "/data/sqlite/sqlite_dbs")
  >>> def tag_mappings(): return [name.decode() for (name,) in db.execute("SELECT tag_name FROM bonsai_tag_mapping ORDER BY tag_name")]
  >>> tag_mappings()
  ['tags/first_tag', 'tags/second_tag']

  $ monolode start git
  git server is up at * (pid *) (glob)
  $ monolode clone repo repo 2>/dev/null
  $ cd repo
  $ git show-ref --tags
  8963e1f55d1346a07c3aec8c8fc72bf87d0452b1 refs/tags/first_tag
  ce5a26ba55c422e8e3960224153ef5cf35e75b14 refs/tags/second_tag

# Convert first_tag from an annotated tag to a lightweight tag on a new commit
  $ echo "this is file3" > file3
  $ git add file3
  $ git commit -qam "Add file3"
  $ git tag -f first_tag
  Updated tag 'first_tag' (was 8963e1f)
  $ git push origin --force HEAD:refs/tags/first_tag
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   + 8ce3eae...bfc616e HEAD -> first_tag (forced update)

# The stale first_tag mapping row is deleted in the same transaction as the
# bookmark move (contrast S520024), leaving only second_tag
  >>> tag_mappings()
  ['tags/second_tag']
  >>> [name.decode() for (name,) in db.execute("SELECT name FROM bookmarks WHERE name LIKE 'tags/%' ORDER BY name")]
  ['tags/first_tag', 'tags/second_tag']

# A fresh clone succeeds, with first_tag at the new commit
  $ cd "$TESTTMP"
  $ monolode clone repo new_repo 2>/dev/null
  $ cd new_repo
  $ git show-ref --tags
  bfc616ee3980b461c7d38caa901fa591aa776631 refs/tags/first_tag
  ce5a26ba55c422e8e3960224153ef5cf35e75b14 refs/tags/second_tag

# Pushing a new annotated tag writes its mapping row in the bookmark transaction
  $ cd "$TESTTMP/repo"
  $ git tag -a -m "third tag" third_tag
  $ git push origin refs/tags/third_tag
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   * [new tag]         third_tag -> third_tag
  >>> tag_mappings()
  ['tags/second_tag', 'tags/third_tag']
  $ cd "$TESTTMP"
  $ monolode clone repo new_repo_third 2>/dev/null
  $ cd new_repo_third
  $ git show-ref third_tag
  be113a7a3bb74c0e5697be441011037a71c5a33e refs/tags/third_tag

# A nested annotated tag: the inner tag is in the pack but not pushed as its
# own ref, and still gets a mapping row
  $ cd "$TESTTMP/repo"
  $ git config advice.nestedTag false
  $ git tag -a -m "inner" inner_tag HEAD
  $ git tag -a -m "outer" outer_tag inner_tag
  $ git push origin refs/tags/outer_tag
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   * [new tag]         outer_tag -> outer_tag
  >>> tag_mappings()
  ['inner_tag', 'tags/outer_tag', 'tags/second_tag', 'tags/third_tag']

# A clone of the nested tag succeeds
  $ cd "$TESTTMP"
  $ monolode clone repo new_repo_nested 2>/dev/null
  $ cd new_repo_nested
  $ git show-ref -d outer_tag inner_tag
  9ed3e91d3db3250a4c8518b32fd6b61fc72c620b refs/tags/outer_tag
  bfc616ee3980b461c7d38caa901fa591aa776631 refs/tags/outer_tag^{}
