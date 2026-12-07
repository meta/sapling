# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

  $ . "${TEST_FIXTURES}/library.sh"

A hook defined once and attached by two bookmark rules: limit_filesize runs on
every bookmark but those under unchecked/, and master_bookmark attaches it too.
  $ HOOKS_SCUBA_LOGGING_PATH="$TESTTMP/hooks-scuba.json" setup_mononoke_config
  $ cat >> "$TESTTMP/mononoke-config/repos/repo/server.toml" <<'EOF'
  > [hook_definitions.limit_filesize]
  > options_json = '{"limits": [{"path_regex": ".*", "max_bytes": 10}]}'
  > bypasses = [{commit_message = "@allow-large-files"}]
  > [hook_definitions.always_fail]
  > implementation = "always_fail_changeset"
  > [bookmark_rules.all]
  > includes = [{regex = ".*"}]
  > excludes = [{regex = "unchecked/.*"}]
  > hooks = {limit_filesize = true, always_fail = false}
  > [bookmark_rules.main]
  > includes = [{name = "master_bookmark"}]
  > hooks = {limit_filesize = true}
  > EOF

  $ setup_common_hg_configs
  $ cd "$TESTTMP"
  $ cat >> "$HGRCPATH" <<EOF
  > [ui]
  > ssh="$DUMMYSSH"
  > EOF
  $ testtool_drawdag -R repo --derive-all <<EOF 2>/dev/null
  > A-B-C
  > # bookmark: C master_bookmark
  > EOF
  $ start_and_wait_for_mononoke_server
  $ hg clone -q mono:repo repo2 --noupdate
  $ cd repo2
  $ cat >> .hg/hgrc <<EOF
  > [extensions]
  > pushrebase=
  > amend=
  > EOF

A large file is refused on master_bookmark, by one run of the hook:
  $ hg up -q "min(all())"
  $ echo 11111111111 > largefile
  $ hg ci -Aqm largefile
  $ hg push -r . --to master_bookmark 2>&1 | grep -c "limit_filesize for"
  1
  $ hg push -r . --to master_bookmark 2>&1 | grep "File size limit"
  remote:     limit_filesize for *: File size limit is 10 bytes. You tried to push file largefile that is over the limit (12 bytes, 1.20x the limit). This limit is enforced for files matching the following regex: ".*". (glob)

No rule attaches it under unchecked/:
  $ hg push -r . --to unchecked/large --create -q

The bypass works:
  $ hg commit --amend -qm "@allow-large-files"
  $ hg push -r . --to master_bookmark -q
