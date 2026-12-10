# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible
#require git

With atomic tag mapping, the mapping row is written in the bookmark
transaction, after hooks run, so `block_unannotated_tags` must trust the
server's own annotated-tag signal.

  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo repo --git
  created repo repo (id 1)
  $ monolode knobs set scm/mononoke:git_atomic_tag_mapping true
  set scm/mononoke:git_atomic_tag_mapping (bools)
  $ monolode config set -R repo \
  >   'repo_config.hook_definitions={"block_unannotated_tags": {"options_json": "{}"}}' \
  >   'repo_config.bookmark_rules={"all": {"includes": [{"regex": ".*"}], "hooks": {"block_unannotated_tags": true}}}'
  set repo_config.hook_definitions in the RepoSpec for repo
  set repo_config.bookmark_rules in the RepoSpec for repo

# Setup git repository with a baseline annotated tag
  $ GIT_REPO_ORIGIN="$TESTTMP/origin/repo-git"
  $ git init -q "$GIT_REPO_ORIGIN"
  $ cd "$GIT_REPO_ORIGIN"
  $ echo "this is file1" > file1
  $ git add file1
  $ git commit -qam "Add file1"
  $ git tag -a -m "new tag" first_tag
  $ cd "$TESTTMP"
  $ gitimport -R repo --log-level WARN "$GIT_REPO_ORIGIN" --generate-bookmarks full-repo
  >>> import sqlite3
  >>> db = sqlite3.connect(getenv("MONOLODE_DIR") + "/data/sqlite/sqlite_dbs")
  >>> def tag_mappings(): return [name.decode() for (name,) in db.execute("SELECT tag_name FROM bonsai_tag_mapping ORDER BY tag_name")]
  >>> tag_mappings()
  ['tags/first_tag']

  $ monolode start git
  git server is up at * (pid *) (glob)
  $ monolode clone repo repo 2>/dev/null
  $ cd repo

# (a) A brand-new annotated tag is accepted, and its mapping row is written
  $ git tag -a -m "annotated" annotated_tag
  $ git push origin annotated_tag
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   * [new tag]         annotated_tag -> annotated_tag
  >>> tag_mappings()
  ['tags/annotated_tag', 'tags/first_tag']

# (b) A lightweight tag is still rejected
  $ git tag lightweight_tag
  $ git push origin lightweight_tag
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   ! [remote rejected] lightweight_tag -> lightweight_tag (hooks failed:
    block_unannotated_tags for 8ce3eae44760b500bf3f2c3922a95dcd3c908e9e: The un-annotated tag "tags/lightweight_tag" is not allowed in this repository.
  Use 'git tag [ -a | -s ]' for tags you want to propagate.
  
  For more information about hooks and bypassing, refer https://fburl.com/wiki/mb4wtk1j)
  error: failed to push some refs to 'https://localhost:$LOCAL_PORT/repos/git/ro/repo.git'
  [1]
  >>> tag_mappings()
  ['tags/annotated_tag', 'tags/first_tag']

# (c) An atomic push of two fresh annotated tags accepts both
  $ git tag -a -m "atomic one" atomic_annotated_one
  $ git tag -a -m "atomic two" atomic_annotated_two
  $ git push --atomic origin atomic_annotated_one atomic_annotated_two
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   * [new tag]         atomic_annotated_one -> atomic_annotated_one
   * [new tag]         atomic_annotated_two -> atomic_annotated_two
  >>> tag_mappings()
  ['tags/annotated_tag', 'tags/atomic_annotated_one', 'tags/atomic_annotated_two', 'tags/first_tag']

# (d) An atomic push of a fresh annotated and a fresh lightweight tag: the
# lightweight tag is rejected, so the push fails and neither ref is written
  $ git tag -a -m "mixed annotated" atomic_mixed_annotated
  $ git tag atomic_mixed_lightweight
  $ git push --atomic origin atomic_mixed_annotated atomic_mixed_lightweight
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   ! [remote rejected] atomic_mixed_annotated -> atomic_mixed_annotated (Atomic bookmark update failed with error: hooks failed:
    block_unannotated_tags for 609d5d5ebbd78ff05c51516587dff147fa426f79: The un-annotated tag "tags/atomic_mixed_lightweight" is not allowed in this repository.
  Use 'git tag [ -a | -s ]' for tags you want to propagate.
  
  For more information about hooks and bypassing, refer https://fburl.com/wiki/mb4wtk1j)
   ! [remote rejected] atomic_mixed_lightweight -> atomic_mixed_lightweight (Atomic bookmark update failed with error: hooks failed:
    block_unannotated_tags for 609d5d5ebbd78ff05c51516587dff147fa426f79: The un-annotated tag "tags/atomic_mixed_lightweight" is not allowed in this repository.
  Use 'git tag [ -a | -s ]' for tags you want to propagate.
  
  For more information about hooks and bypassing, refer https://fburl.com/wiki/mb4wtk1j)
  error: failed to push some refs to 'https://localhost:$LOCAL_PORT/repos/git/ro/repo.git'
  [1]
  >>> tag_mappings()
  ['tags/annotated_tag', 'tags/atomic_annotated_one', 'tags/atomic_annotated_two', 'tags/first_tag']
