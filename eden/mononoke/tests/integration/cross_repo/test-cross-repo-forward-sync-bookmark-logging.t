# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

  $ export LARGE_REPO_ID=0
  $ export SMALL_REPO_ID=1
  $ export BOOKMARK_SCRIBE_CATEGORY=mononoke_bookmark
  $ . "${TEST_FIXTURES}/library.sh"
  $ . "${TEST_FIXTURES}/library-push-redirector.sh"

  $ XREPOSYNC=1 init_large_small_repo
  Adding synced mapping entry
  Starting Mononoke server
  $ mkdir -p "$TESTTMP/scribe_logs"
  $ touch "$TESTTMP/scribe_logs/$BOOKMARK_SCRIBE_CATEGORY"

  $ function x_repo_sync_once {
  >   mononoke_x_repo_sync 1 0 --scribe-logging-directory "$TESTTMP/scribe_logs" tail --catch-up-once |& grep "processing log entry"
  > }
  $ function xreposync_bookmark_log {
  >   jq -r 'select(.update_reason == "xreposync") | [.repo_name, .bookmark_name, .operation] | @tsv' < "$TESTTMP/scribe_logs/$BOOKMARK_SCRIBE_CATEGORY"
  > }

Create a bookmark in the small repo and forward-sync it.

  $ quiet testtool_drawdag -R small-mon <<EOF
  > S_B-S_C-S_D
  > # exists: S_B $S_B
  > # modify: S_C feature_file "first"
  > # modify: S_D feature_file "second"
  > # bookmark: S_C feature
  > EOF
  $ x_repo_sync_once
  [INFO] processing log entry #* (glob)
  $ mononoke_admin bookmarks -R large-mon get bookprefix/feature > /dev/null

Move it and forward-sync the move.

  $ quiet mononoke_admin bookmarks -R small-mon set feature "$S_D"
  $ x_repo_sync_once
  [INFO] processing log entry #* (glob)

Delete it and forward-sync the deletion.

  $ quiet mononoke_admin bookmarks -R small-mon delete feature
  $ x_repo_sync_once
  [INFO] processing log entry #* (glob)
  $ mononoke_admin bookmarks -R large-mon list | grep -c 'bookprefix/feature' || true
  0

Each move the sync job made in the large repo reached the bookmark Scribe
category.

  $ xreposync_bookmark_log
  large-mon	bookprefix/feature	create
  large-mon	bookprefix/feature	update
  large-mon	bookprefix/feature	delete

With the killswitch off, forward-synced moves are not logged.

  $ merge_just_knobs <<EOF
  > {
  >   "bools": {
  >     "scm/mononoke:enable_x_repo_sync_job_bookmark_logging": false
  >   }
  > }
  > EOF
  $ quiet mononoke_admin bookmarks -R small-mon set feature "$S_C"
  $ x_repo_sync_once
  [INFO] processing log entry #* (glob)
  $ mononoke_admin bookmarks -R large-mon get bookprefix/feature > /dev/null
  $ xreposync_bookmark_log
  large-mon	bookprefix/feature	create
  large-mon	bookprefix/feature	update
  large-mon	bookprefix/feature	delete
