# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#require jq
#debugruntest-compatible

#include "lib-hook-repo.t"

  $ cat > limit_filesize.json <<'EOF'
  > {
  >   "limits": [
  >     {
  >       "path_regex": ".*",
  >       "max_bytes": 10
  >     }
  >   ]
  > }
  > EOF
  $ monolode config set -R repo \
  >   'repo_config.hook_definitions={
  >     "limit_filesize": {
  >       "options_json": '"$(jq tojson limit_filesize.json)"',
  >       "bypasses": [{"commit_message": "@allow-large-files"}]
  >     }
  >   }' \
  >   'repo_config.bookmark_rules={"main": {"includes": [{"name": "main"}], "hooks": {"limit_filesize": true}}}'
  set repo_config.hook_definitions in the RepoSpec for repo
  set repo_config.bookmark_rules in the RepoSpec for repo

#include "lib-hook-client.t"

A file within the limit is accepted.
  $ sl up -q "min(all())"
  $ echo 1 > 1
  $ sl ci -Aqm 1
  $ sl push -r . --to main
  pushing rev 76fbeba29dc6 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, 76fbeba29dc6] (1 commit) to remote bookmark main
  2 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to 562a1c4bd38b

A file over the limit is rejected.
  $ LARGE_CONTENT=11111111111
  $ sl up -q "min(all())"
  $ echo "$LARGE_CONTENT" > largefile
  $ sl ci -Aqm largefile
  $ sl push -r . --to main
  pushing rev bb0f06edf23b to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, bb0f06edf23b] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    limit_filesize for 3385c5f7ac940559b7cde1d75c3f7103d560072e3078e455105f697e8879155f: File size limit is 10 bytes. You tried to push file largefile that is over the limit (12 bytes, 1.20x the limit). This limit is enforced for files matching the following regex: ".*".
  
  WHY THIS IS BLOCKED: Large files have ongoing infrastructure costs — they impact caching systems, Mononoke, biggrep indexing, and permanent backups used by 30,000+ engineers.
  
  ALTERNATIVES TO CONSIDER:
  - Manifold: Store large binaries in blob storage
  - Dotslash: Distribute large tools without checking them in
  - Buckify: Package binaries as Buck-managed dependencies
  - LFS: Use Git LFS for large files that must be versioned
  - Split files: Break large files into smaller pieces
  
  IF ALTERNATIVES DO NOT WORK:
  1. Add @allow-large-files to your commit message (using `sl amend -e`).
  2. Request bypass approval at https://fburl.com/support/sourcecontrol.
  
  See https://fburl.com/landing_big_diffs for more details.
  [255]

The bypass string in the commit message lets it through.
  $ sl commit --amend -m "@allow-large-files"
  $ sl push -r . --to main
  pushing rev f85dc11d0c46 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 0 trees for upload
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, f85dc11d0c46] (1 commit) to remote bookmark main
  3 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to fa9c7742290e
