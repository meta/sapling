# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible
#require git

#include "lib-git-push-setup.t"

  $ GIT_REPO_ORIGIN="${TESTTMP}/origin/repo-git"

# Setup git repository. File1 should be large enough that Git creates a delta
# for its second version.
  $ monolode clone repo "$GIT_REPO_ORIGIN" 2>/dev/null
  $ cd "$GIT_REPO_ORIGIN"
  $ echo "AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1." > file1
  $ git add .
  $ git commit -qam "Add file1"
  $ echo "AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile1.AddFile2." > file1
  $ echo "This is file2" > file2.txt
  $ git add .
  $ git commit -qam "Modified file1, Added file2"
# Get list of all objects for verification later
  $ git rev-list --objects --all | git cat-file --batch-check='%(objectname) %(objecttype) %(rest)' | sort > $TESTTMP/object_list

# Push Git repository to Mononoke with a hand-built receive-pack request. The
# pkt-line length prefix counts its own 4 bytes: the command line
#   "<40 zeros> <commit> refs/heads/main\0 report-status quiet object-format=sha1"
# is 137 bytes -> +4 = 141 = 0x8d -> "008d". A flush-pkt "0000" and the
# packfile follow.
  $ git pack-objects --all --stdout > $TESTTMP/packfile
  $ last_commit=$(git rev-parse HEAD)
  $ ZERO="0000000000000000000000000000000000000000"
  $ capabilities="report-status quiet object-format=sha1"
  $ printf "008d$ZERO $last_commit refs/heads/main\0 $capabilities" > $TESTTMP/push_data
  $ echo -n "0000" >> $TESTTMP/push_data
  $ cat $TESTTMP/packfile >> $TESTTMP/push_data
  $ sslcurlas client0 -s -X POST "https://localhost:$(monolode port git)/repos/git/ro/repo.git/git-receive-pack" \
  >   -H 'Content-Type: application/x-git-receive-pack-request' \
  >   -H 'Accept: application/x-git-receive-pack-result' \
  >   -H 'Accept-Encoding: deflate, gzip, br' \
  >   --data-binary "@$TESTTMP/push_data" -w "\nResponse code: %{http_code}\n"
  *unpack ok (glob)
  *ok refs/heads/main (glob)
  * (glob)
  Response code: 200

# Clone the repo from Mononoke and validate that the push worked
  $ monolode clone repo "$TESTTMP/check_repo" 2>/dev/null
  $ cd "$TESTTMP/check_repo"
  $ git rev-list --objects --all | git cat-file --batch-check='%(objectname) %(objecttype) %(rest)' | sort > $TESTTMP/new_object_list
  $ diff $TESTTMP/new_object_list $TESTTMP/object_list
