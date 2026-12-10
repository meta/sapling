# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#require jq
#debugruntest-compatible

  $ export LC_ALL=en_US.UTF-8 LANG=en_US.UTF-8 LANGUAGE=en_US.UTF-8

#include "lib-hook-repo.t"

  $ cat > no_windows_filenames.json <<EOF
  > {
  >   "allowed_paths": "^fbcode/videoinfra|^fbcode/transient_analysis|^fbcode/tupperware|^fbcode/realtime|^fbcode/npe|^fbcode/axon|^fbcode/ame|^third-party/rpms|^opsfiles/|^fbobjc/Libraries/Lexical/",
  >   "illegal_filename_message": "ABORT: Illegal windows filename: \${filename}. Name and path of file in windows should not match regex \${illegal_pattern}"  
  > }
  > EOF
  $ monolode config set -R repo \
  >   'repo_config.hook_definitions={
  >     "no_windows_filenames": {
  >       "options_json": '"$(jq tojson no_windows_filenames.json)"',
  >       "bypasses": [{"pushvar": "ALLOW_BAD_WINDOWS_FILENAMES=true"}]
  >     }
  >   }' \
  >   'repo_config.bookmark_rules={"main": {"includes": [{"name": "main"}], "hooks": {"no_windows_filenames": true}}}'
  set repo_config.hook_definitions in the RepoSpec for repo
  set repo_config.bookmark_rules in the RepoSpec for repo

#include "lib-hook-client.t"

  $ sl up -q "min(all())"
  $ echo "ok"  > "com"
  $ sl ci -Aqm success
  $ sl push -r . --to main
  pushing rev 8c52c327cb35 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, 8c52c327cb35] (1 commit) to remote bookmark main
  2 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to b471ee03eaae

  $ sl up -q "min(all())"
  $ echo "bad" > "COM5"
  $ sl ci -Aqm failure
  warning: filename contains 'COM5', which is reserved on Windows: COM5
  $ sl push -r . --to main
  pushing rev 6dfbf17e5980 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, 6dfbf17e5980] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    no_windows_filenames for 0b875bcaac0545e0c501df5a5e662d84e40090944c7b8af21eb5cc48e79d1fe0: ABORT: Illegal windows filename: COM5. Name and path of file in windows should not match regex (^(?i)((((com|lpt)\d)|con|prn|aux|nul))($|\.))|<|>|:|"|/|\\|\||\?|\*|[\x00-\x1F]|(\.| )$
  [255]

  $ sl up -q "min(all())"
  $ echo "bad" > "nul.txt"
  $ sl ci -Aqm failure
  warning: filename contains 'nul', which is reserved on Windows: nul.txt
  $ sl push -r . --to main
  pushing rev df11f23e77f0 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, df11f23e77f0] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    no_windows_filenames for 3a7ab9a2902a32f339ca191335856cf03351513592a299b1d9f0e01294661b88: ABORT: Illegal windows filename: nul.txt. Name and path of file in windows should not match regex (^(?i)((((com|lpt)\d)|con|prn|aux|nul))($|\.))|<|>|:|"|/|\\|\||\?|\*|[\x00-\x1F]|(\.| )$
  [255]

  $ sl up -q "min(all())"
  $ mkdir dir
  $ echo "bad" > dir/CoN.txt
  $ sl ci -Aqm failure
  warning: filename contains 'CoN', which is reserved on Windows: dir/CoN.txt
  $ sl push -r . --to main
  pushing rev 3e9105459e59 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 2 trees for upload
  edenapi: uploaded 2 trees
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, 3e9105459e59] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    no_windows_filenames for eaf9ba2217b5642a51d181f31e38113815d1ed496d2a649020bd73e012ed6cb9: ABORT: Illegal windows filename: dir/CoN.txt. Name and path of file in windows should not match regex (^(?i)((((com|lpt)\d)|con|prn|aux|nul))($|\.))|<|>|:|"|/|\\|\||\?|\*|[\x00-\x1F]|(\.| )$
  [255]

  $ sl up -q "min(all())"
  $ mkdir dir
  $ echo "ok" > dir/Icon.txt
  $ sl ci -Aqm success
  $ sl push -r . --to main
  pushing rev 31fccd21dd5a to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 2 trees for upload
  edenapi: uploaded 2 trees
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, 31fccd21dd5a] (1 commit) to remote bookmark main
  3 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to dfe4ddf9cd13

  $ sl up -q "min(all())"
  $ mkdir dir
  $ echo "ok" > dir/Icom5
  $ sl ci -Aqm success
  $ sl push -r . --to main
  pushing rev e268f3d11d0d to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 2 trees for upload
  edenapi: uploaded 2 trees
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, e268f3d11d0d] (1 commit) to remote bookmark main
  4 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to e3acbaf68db0

  $ sl up -q "min(all())"
  $ mkdir con
  $ echo "bad" > con/foo
  $ sl ci -Aqm failure
  warning: filename contains 'con', which is reserved on Windows: con/foo
  $ sl push -r . --to main
  pushing rev 10c460e53000 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 2 trees for upload
  edenapi: uploaded 2 trees
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, 10c460e53000] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    no_windows_filenames for 4fb7d2160561a5ba4fc5d340ac8cd597e27b6c37e8dcca3a68fd85d711ad79a8: ABORT: Illegal windows filename: con/foo. Name and path of file in windows should not match regex (^(?i)((((com|lpt)\d)|con|prn|aux|nul))($|\.))|<|>|:|"|/|\\|\||\?|\*|[\x00-\x1F]|(\.| )$
  [255]
