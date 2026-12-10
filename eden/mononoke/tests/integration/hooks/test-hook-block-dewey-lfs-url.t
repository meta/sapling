# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible

#include "lib-hook-repo.t"

  $ monolode config set -R repo \
  >   'repo_config.hook_definitions={"block_dewey_lfs_url": {}, "block_dewey_lfs_url_on_new_bookmark": {}}' \
  >   'repo_config.bookmark_rules={
  >     "all": {
  >       "includes": [{"regex": ".*"}],
  >       "hooks": {"block_dewey_lfs_url": true, "block_dewey_lfs_url_on_new_bookmark": true}
  >     }
  >   }'
  set repo_config.hook_definitions in the RepoSpec for repo
  set repo_config.bookmark_rules in the RepoSpec for repo

#include "lib-hook-client.t"

A commit that does not touch .lfsconfig is accepted.

  $ sl up -q tip
  $ echo somefile > somefile && sl add somefile && sl ci -m somefile
  $ sl push -r . --to main
  pushing rev 11786a9cac35 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (0a489c6e2d2c, 11786a9cac35] (1 commit) to remote bookmark main
  0 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to 11786a9cac35

So is one whose .lfsconfig sets an allowed URL,

  $ echo "[lfs]" > .lfsconfig
  $ echo "	url = https://lfs.example.com" >> .lfsconfig
  $ sl ci -Aqm "allowed lfs url"
  $ sl push -r . --to main
  pushing rev 408446b6afde to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (11786a9cac35, 408446b6afde] (1 commit) to remote bookmark main
  0 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to 408446b6afde

and one whose .lfsconfig sets no lfs.url.

  $ echo "[core]" > .lfsconfig
  $ echo "	repositoryformatversion = 0" >> .lfsconfig
  $ sl ci -Aqm "no lfs url"
  $ sl push -r . --to main
  pushing rev c35dccb7ea4d to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (408446b6afde, c35dccb7ea4d] (1 commit) to remote bookmark main
  0 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to c35dccb7ea4d

A commit whose .lfsconfig points at dewey-lfs is rejected,

  $ echo "[lfs]" > .lfsconfig
  $ echo "	url = https://dewey-lfs.vip.facebook.com" >> .lfsconfig
  $ sl ci -Aqm "dewey lfs url"
  $ sl push -r . --to main
  pushing rev d88b641c9edb to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (c35dccb7ea4d, d88b641c9edb] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    block_dewey_lfs_url for bc66a00cc58e72744d26fe3f0ddc68a63fb0c62f3bf207d459fec7e196345429: The .lfsconfig file sets lfs.url to "https://dewey-lfs.vip.facebook.com". The hardcoded dewey-lfs.vip.facebook.com URL must be removed as part of the Dewey LFS to Mononoke LFS migration tracked in S629462. Hardcoding an lfs.url for the internal LFS server is no longer required at Meta. Please remove the lfs.url setting from .lfsconfig.
  [255]
  $ sl hide -q .

also with a trailing slash on the URL,

  $ echo "[lfs]" > .lfsconfig
  $ echo "	url = https://dewey-lfs.vip.facebook.com/" >> .lfsconfig
  $ sl ci -Aqm "dewey lfs url trailing slash"
  $ sl push -r . --to main
  pushing rev fd959892bed1 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (c35dccb7ea4d, fd959892bed1] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    block_dewey_lfs_url for e3788fa532088000517709ef61e8e5f1444bc55318474e4379085ab7843ae439: The .lfsconfig file sets lfs.url to "https://dewey-lfs.vip.facebook.com/". The hardcoded dewey-lfs.vip.facebook.com URL must be removed as part of the Dewey LFS to Mononoke LFS migration tracked in S629462. Hardcoding an lfs.url for the internal LFS server is no longer required at Meta. Please remove the lfs.url setting from .lfsconfig.
  [255]
  $ sl hide -q .

and with the URL in mixed case.

  $ echo "[lfs]" > .lfsconfig
  $ echo "	url = https://Dewey-LFS.VIP.Facebook.com" >> .lfsconfig
  $ sl ci -Aqm "dewey lfs url mixed case"
  $ sl push -r . --to main
  pushing rev 630acfa79d4f to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (c35dccb7ea4d, 630acfa79d4f] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    block_dewey_lfs_url for d44977860fa6251de96a624944762a0ba1e37271122c7f556b670ad56cedf344: The .lfsconfig file sets lfs.url to "https://Dewey-LFS.VIP.Facebook.com". The hardcoded dewey-lfs.vip.facebook.com URL must be removed as part of the Dewey LFS to Mononoke LFS migration tracked in S629462. Hardcoding an lfs.url for the internal LFS server is no longer required at Meta. Please remove the lfs.url setting from .lfsconfig.
  [255]
  $ sl hide -q .

The block_dewey_lfs_url_on_new_bookmark hook (BookmarkHook) blocks creation
of new bookmarks pointing to a changeset whose .lfsconfig sets lfs.url to
the dewey-lfs host, even when the changeset itself does not modify
.lfsconfig (i.e. it inherited the bad URL from an ancestor).

Set up a chain of pre-existing changesets directly via testtool_drawdag.
BadParent has a .lfsconfig with the dewey-lfs URL. CleanChild is its child
that adds an unrelated file. An auxiliary publishing bookmark named
staging points at CleanChild so both changesets are already reachable,
preventing the per-changeset block_dewey_lfs_url hook from firing when
the new bookmark is created.

  $ testtool_drawdag -R repo --print-hg-hashes --no-default-files <<EOF
  > BadParent-CleanChild
  > # modify: BadParent ".lfsconfig" "[lfs]\n\turl = https://dewey-lfs.vip.facebook.com\n"
  > # modify: CleanChild "regular_file" "content"
  > # bookmark: CleanChild staging
  > EOF
  BadParent=* (glob)
  CleanChild=* (glob)

  $ sl pull -q -B staging

Creating a new bookmark pointing to a changeset that inherits the bad
.lfsconfig from an ancestor must be rejected by the BookmarkHook.

  $ sl push -r $CleanChild --to feature_branch --create
  pushing rev 9ca1e172d439 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark feature_branch
  creating remote bookmark feature_branch
  abort: failed to create remote bookmark:
    remote server error: hooks failed:
    block_dewey_lfs_url_on_new_bookmark for 469c3ea7e48db035cf925066f0fc986be15da4baff0e6baa7617dcc607c5d719: The .lfsconfig file sets lfs.url to "https://dewey-lfs.vip.facebook.com". The hardcoded dewey-lfs.vip.facebook.com URL must be removed as part of the Dewey LFS to Mononoke LFS migration tracked in S629462. Hardcoding an lfs.url for the internal LFS server is no longer required at Meta. Please remove the lfs.url setting from .lfsconfig.
  [255]

Creating a new bookmark pointing to a clean changeset must succeed.

  $ testtool_drawdag -R repo --print-hg-hashes --no-default-files <<EOF
  > GoodCommit
  > # modify: GoodCommit "good_file" "content"
  > # bookmark: GoodCommit staging_clean
  > EOF
  GoodCommit=* (glob)

  $ sl pull -q -B staging_clean
  $ sl push -r $GoodCommit --to clean_feature_branch --create
  pushing rev 149c4b8b0855 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark clean_feature_branch
  creating remote bookmark clean_feature_branch
