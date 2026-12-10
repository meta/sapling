# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#require jq
#debugruntest-compatible

#include "lib-hook-repo.t"

  $ cat > block_unclean_merge_commits.json <<EOF
  > {
  >  "only_check_branches_matching_regex": "main"
  > }
  > EOF
  $ monolode config set -R repo \
  >   'repo_config.hook_definitions={
  >     "block_unclean_merge_commits": {"options_json": '"$(jq tojson block_unclean_merge_commits.json)"'}
  >   }' \
  >   'repo_config.bookmark_rules={"all": {"includes": [{"regex": ".*"}], "hooks": {"block_unclean_merge_commits": true}}}'
  set repo_config.hook_definitions in the RepoSpec for repo
  set repo_config.bookmark_rules in the RepoSpec for repo

#include "lib-hook-client.t"

  $ setconfig remotenames.selectivepulldefault=main,feature,new_bookmark_not_in_regex,feature2

  $ sl up -q tip
  $ echo file1 > file1 && sl -q addremove && sl commit -m "file1"
  $ sl push -r . --to main
  pushing rev 3c7ceb974a6f to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (0a489c6e2d2c, 3c7ceb974a6f] (1 commit) to remote bookmark main
  0 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to 3c7ceb974a6f
 

  $ sl prev
  0 files updated, 0 files merged, 1 files removed, 0 files unresolved
  [0a489c] c
  $ echo file1differentcontent > file1 && sl -q addremove && sl commit -m "file1differentcontent"
  $ sl push -r . --to feature --create
  pushing rev 63a68d44f9cf to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark feature
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  creating remote bookmark feature

  $ sl checkout main
  1 files updated, 0 files merged, 0 files removed, 0 files unresolved
  $ sl log -G -T '{desc} [{phase};{node|short}] {remotenames}'
  o  file1differentcontent [public;63a68d44f9cf] remote/feature
  │
  │ @  file1 [public;3c7ceb974a6f] remote/main
  ├─╯
  o  c [public;0a489c6e2d2c]
  │
  o  b [public;fd8f618199ae]
  │
  o  a [public;623cdcdd7586]
  $ sl merge feature
  merging file1
  warning: 1 conflicts while merging file1! (edit, then use 'sl resolve --mark')
  0 files updated, 0 files merged, 0 files removed, 1 files unresolved
  use 'sl resolve' to retry unresolved file merges or 'sl goto -C .' to abandon
  [1]
Resolve the conflict with completely new data.
  $ echo "file 1 unique content" > file 1
  $ sl resolve --mark --all
  (no more unresolved files)
  $ sl commit -m "merge commit"
  $ sl log -G -T '{desc} [{phase};{node|short}] {remotenames}'
  @    merge commit [draft;9810592ad7f8]
  ├─╮
  │ o  file1differentcontent [public;63a68d44f9cf] remote/feature
  │ │
  o │  file1 [public;3c7ceb974a6f] remote/main
  ├─╯
  o  c [public;0a489c6e2d2c]
  │
  o  b [public;fd8f618199ae]
  │
  o  a [public;623cdcdd7586]

The push fails, as the merge commit introduces new data.
  $ sl push -r . --to main
  pushing rev 9810592ad7f8 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (3c7ceb974a6f, 9810592ad7f8] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    block_unclean_merge_commits for bd8fe12bcecc5d44586b1010703591b3d5c1858e594f82b73717dc6f2ca0802e: The bookmark matching regex main can't have merge commits with conflicts, even if they have been resolved
  [255]

Resolve the conflict by taking one parent's changes instead. The push succeeds.
  $ echo file1 > file1
  $ sl amend
  $ sl log -G -T '{desc} [{phase};{node|short}] {remotenames}'
  @    merge commit [draft;c642db156193]
  ├─╮
  │ o  file1differentcontent [public;63a68d44f9cf] remote/feature
  │ │
  o │  file1 [public;3c7ceb974a6f] remote/main
  ├─╯
  o  c [public;0a489c6e2d2c]
  │
  o  b [public;fd8f618199ae]
  │
  o  a [public;623cdcdd7586]
  $ sl push -r . --to main
  pushing rev c642db156193 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 0 trees for upload
  edenapi: uploaded 1 changeset
  pushrebasing stack (3c7ceb974a6f, c642db156193] (1 commit) to remote bookmark main
  0 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to c642db156193

Set up a conflicting merge on bookmarks that the hook's regex does not cover.
  $ sl up -q tip
  $ echo file2 > file2 && sl -q addremove && sl commit -m "file2"
  $ sl log -G -T '{desc} [{phase};{node|short}] {remotenames}'
  @  file2 [draft;ccc9b0a84d87]
  │
  o    merge commit [public;c642db156193] remote/main
  ├─╮
  │ o  file1differentcontent [public;63a68d44f9cf] remote/feature
  │ │
  o │  file1 [public;3c7ceb974a6f]
  ├─╯
  o  c [public;0a489c6e2d2c]
  │
  o  b [public;fd8f618199ae]
  │
  o  a [public;623cdcdd7586]
  $ sl push -r . --to new_bookmark_not_in_regex --create
  pushing rev ccc9b0a84d87 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark new_bookmark_not_in_regex
  edenapi: queue 1 commit for upload
  edenapi: queue 2 files for upload
  edenapi: uploaded 2 files
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  creating remote bookmark new_bookmark_not_in_regex


  $ sl prev
  0 files updated, 0 files merged, 3 files removed, 0 files unresolved
  [c642db] merge commit
  $ echo file2differentcontent > file1 && sl -q addremove && sl commit -m "file2differentcontent"
  $ sl log -G -T '{desc} [{phase};{node|short}] {remotenames}'
  @  file2differentcontent [draft;669e5b2aeafd]
  │
  │ o  file2 [public;ccc9b0a84d87] remote/new_bookmark_not_in_regex
  ├─╯
  o    merge commit [public;c642db156193] remote/main
  ├─╮
  │ o  file1differentcontent [public;63a68d44f9cf] remote/feature
  │ │
  o │  file1 [public;3c7ceb974a6f]
  ├─╯
  o  c [public;0a489c6e2d2c]
  │
  o  b [public;fd8f618199ae]
  │
  o  a [public;623cdcdd7586]
  $ sl push -r . --to feature2 --create
  pushing rev 669e5b2aeafd to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark feature2
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  creating remote bookmark feature2

  $ sl checkout new_bookmark_not_in_regex
  4 files updated, 0 files merged, 0 files removed, 0 files unresolved
  $ sl merge feature2
  1 files updated, 0 files merged, 0 files removed, 0 files unresolved
  (branch merge, don't forget to commit)
  $ sl resolve -t internal:local --all
  (no more unresolved files)
  $ sl commit -m "merge commit2"
  $ sl log -G -T '{desc} [{phase};{node|short}] {remotenames}'
  @    merge commit2 [draft;30e8593290e2]
  ├─╮
  │ o  file2differentcontent [public;669e5b2aeafd] remote/feature2
  │ │
  o │  file2 [public;ccc9b0a84d87] remote/new_bookmark_not_in_regex
  ├─╯
  o    merge commit [public;c642db156193] remote/main
  ├─╮
  │ o  file1differentcontent [public;63a68d44f9cf] remote/feature
  │ │
  o │  file1 [public;3c7ceb974a6f]
  ├─╯
  o  c [public;0a489c6e2d2c]
  │
  o  b [public;fd8f618199ae]
  │
  o  a [public;623cdcdd7586]
The push succeeds, as the bookmark does not match the regex.
  $ sl push -r . --to new_bookmark_not_in_regex
  pushing rev 30e8593290e2 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark new_bookmark_not_in_regex
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (ccc9b0a84d87, 30e8593290e2] (1 commit) to remote bookmark new_bookmark_not_in_regex
  0 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark new_bookmark_not_in_regex to 30e8593290e2
