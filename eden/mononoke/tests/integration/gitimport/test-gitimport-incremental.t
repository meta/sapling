# (c) Meta Platforms, Inc. and affiliates. Confidential and proprietary.

#debugruntest-compatible
#require git

#include "lib-gitimport.t"
  $ monolode create-repo repo --git
  created repo repo (id 1)
  $ GIT_REPO="$TESTTMP/repo-git"
  $ mkdir "$GIT_REPO"
  $ cd "$GIT_REPO"
  $ git init -q
  $ echo base > base
  $ git add base
  $ git commit -qm base
  $ BASE=$(git rev-parse HEAD)
  $ git branch release
  $ git checkout -qb unmanaged
  $ echo unmanaged > unmanaged
  $ git add unmanaged
  $ git commit -qm unmanaged
  $ UNMANAGED=$(git rev-parse HEAD)
  $ git checkout -q main
  $ cd "$TESTTMP"
  $ function incremental() { local refs="$1"; shift; gitimport -R repo "$GIT_REPO" --generate-bookmarks --suppress-ref-mapping --bypass-non-fast-forward --include-refs "$refs" "$@" incremental > "$TESTTMP/phases.log" 2> "$TESTTMP/import.log" || { cat "$TESTTMP/import.log"; return 1; }; }
  $ function bookmark_is() { local name="$1"; test "$(sql "SELECT lower(hex(g.git_sha1)) FROM bookmarks b JOIN bonsai_git_mapping g ON b.changeset_id=g.bcs_id AND b.repo_id=g.repo_id WHERE CAST(b.name AS TEXT)='$name'")" = "$2"; }
  $ function mapping_count() { sql "SELECT count(*) FROM bonsai_git_mapping"; }
  $ SELECTED=refs/heads/main,refs/heads/release

Only selected histories are imported; unrelated Git tips and Mononoke bookmarks survive.

  $ incremental "$SELECTED"
  $ cat "$TESTTMP/phases.log"
  $ mapping_count
  1
  $ bookmark_is heads/main "$BASE"
  $ bookmark_is heads/release "$BASE"
  $ admin bookmarks -R repo get heads/unmanaged
  (not set)
  $ admin bookmarks -R repo set heads/unmanaged "git=$BASE" > /dev/null

An ordinary advance imports its new commit and preserves the other selected head.

  $ cd "$GIT_REPO"
  $ echo main > main
  $ git add main
  $ git commit -qm main
  $ MAIN=$(git rev-parse HEAD)
  $ cd "$TESTTMP"
  $ incremental "$SELECTED"
  $ mapping_count
  2
  $ bookmark_is heads/main "$MAIN"
  $ bookmark_is heads/release "$BASE"

The union includes a separate release tip and an unselected merge parent's missing history.

  $ cd "$GIT_REPO"
  $ git checkout -q release
  $ echo release > release
  $ git add release
  $ git commit -qm release
  $ RELEASE=$(git rev-parse HEAD)
  $ git checkout -qb topic "$BASE"
  $ echo topic > topic
  $ git add topic
  $ git commit -qm topic
  $ TOPIC=$(git rev-parse HEAD)
  $ git checkout -q main
  $ git merge -q --no-ff -m merge topic
  $ MERGE=$(git rev-parse HEAD)
  $ cd "$TESTTMP"
  $ incremental "$SELECTED" --log-import-phases
  $ mapping_count
  5
  $ bookmark_is heads/main "$MERGE"
  $ bookmark_is heads/release "$RELEASE"
  $ bookmark_is heads/unmanaged "$BASE"
  $ sql "SELECT count(*) FROM bonsai_git_mapping WHERE lower(hex(git_sha1))='$TOPIC'"
  1
  $ sql "SELECT count(*) FROM bonsai_git_mapping WHERE lower(hex(git_sha1))='$UNMANAGED'"
  0
  $ sed 's/^gitimport_phase phase=([^ ]*) duration_ms=[0-9]*$/\1/' "$TESTTMP/phases.log"
  main_entered
  startup
  open_repo
  discover_commits
  import_contents
  resolve_refs
  open_managed_repo
  publication
  async_cleanup
  runtime_shutdown
  $ head -n 1 "$TESTTMP/phases.log"
  gitimport_phase phase=main_entered duration_ms=0
  $ grep gitimport_phase "$TESTTMP/import.log" | wc -l
  0

An already-mapped no-op has no new bookmark log entries.

  $ BEFORE=$(sql "SELECT count(*) FROM bookmarks_update_log")
  $ incremental "$SELECTED"
  $ test "$BEFORE" = "$(sql "SELECT count(*) FROM bookmarks_update_log")"
  $ grep 'Nothing to import' "$TESTTMP/import.log"
  [INFO] Nothing to import for repo $TESTTMP/repo-git.

Mapped targets must still publish on force rewind and repair destination drift.

  $ git -C "$GIT_REPO" update-ref refs/heads/main "$BASE"
  $ incremental "$SELECTED"
  $ bookmark_is heads/main "$BASE"
  $ admin bookmarks -R repo set heads/main "git=$MAIN" > /dev/null
  $ incremental "$SELECTED"
  $ bookmark_is heads/main "$BASE"
  $ bookmark_is heads/release "$RELEASE"
  $ bookmark_is heads/unmanaged "$BASE"
  $ mapping_count
  5

Annotated tags are peeled and published even when their target is already mapped.

  $ git -C "$GIT_REPO" tag -a -m selected selected "$BASE"
  $ incremental "$SELECTED,refs/tags/selected"
  $ BASE_BONSAI=$(sql "SELECT lower(hex(bcs_id)) FROM bonsai_git_mapping WHERE lower(hex(git_sha1))='$BASE'")
  $ test "$(admin bookmarks -R repo get tags/selected | tail -1)" = "$BASE_BONSAI"

A missing selected ref fails before importing any new content or publishing a bookmark.

  $ cd "$GIT_REPO"
  $ echo pending > pending
  $ git add pending
  $ git commit -qm pending
  $ PENDING=$(git rev-parse HEAD)
  $ cd "$TESTTMP"
  $ BEFORE=$(sql "SELECT count(*) FROM bookmarks_update_log")
  $ gitimport -R repo "$GIT_REPO" --generate-bookmarks --include-refs refs/heads/main,refs/heads/missing incremental > "$TESTTMP/missing.log" 2>&1
  [1]
  $ grep 'Selected ref does not exist: refs/heads/missing' "$TESTTMP/missing.log" | wc -l
  1
  $ sql "SELECT count(*) FROM bonsai_git_mapping WHERE lower(hex(git_sha1))='$PENDING'"
  0
  $ test "$BEFORE" = "$(sql "SELECT count(*) FROM bookmarks_update_log")"
  $ bookmark_is heads/main "$BASE"

Content refs and unscoped cleanup are explicitly unsupported by incremental mode.

  $ TREE=$(git -C "$GIT_REPO" rev-parse HEAD^{tree})
  $ git -C "$GIT_REPO" update-ref refs/trees/selected "$TREE"
  $ gitimport -R repo "$GIT_REPO" --allow-content-refs --generate-bookmarks --include-refs refs/trees/selected incremental > "$TESTTMP/content.log" 2>&1
  [1]
  $ grep 'Incremental import does not support content ref refs/trees/selected' "$TESTTMP/content.log" | wc -l
  1
  $ gitimport -R repo "$GIT_REPO" --generate-bookmarks --include-refs "$SELECTED" --cleanup-mononoke-bookmarks incremental > "$TESTTMP/cleanup.log" 2>&1
  [1]
  $ grep 'Incremental import does not support bookmark cleanup or reupload' "$TESTTMP/cleanup.log" | wc -l
  1
  $ test "$BEFORE" = "$(sql "SELECT count(*) FROM bookmarks_update_log")"
