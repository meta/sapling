# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

A hook that rejects more than 1,000 files of a commit reports 1,000 of them,
then one entry saying how many more there were, on a push and in a dry run.

  $ . "${TEST_FIXTURES}/library.sh"
  $ hook_test_setup \
  > limit_path_length <(
  >   cat <<CONF
  > config_json='''{
  >   "length_limit": 5
  > }'''
  > CONF
  > )

  $ hg up -q "min(all())"
  $ for x in $(seq 1005); do echo $x > file_$x; done
  $ hg ci -Aqm "1005 files"
  $ COMMIT=$(hg log -r . -T '{node}')
  $ hg push -r . --to master_bookmark > "$TESTTMP/push.out" 2>&1
  [255]

The client splits long server output into chunks, each on its own `remote:`
line, so join them before counting
  $ sed 's/^remote: //' "$TESTTMP/push.out" | tr -d '\n' > "$TESTTMP/push.joined"
  $ grep -o 'exceeds length limit' "$TESTTMP/push.joined" | wc -l
  1000
  $ grep -o '[0-9]* more rejections from this hook are not shown' "$TESTTMP/push.joined"
  5 more rejections from this hook are not shown

  $ start_and_wait_for_scs_server
  $ scsc --json run-hooks -R repo -i "$COMMIT" --to master_bookmark > "$TESTTMP/dry-run.json"
  $ jq -r .outcomes.limit_path_length.reason "$TESTTMP/dry-run.json" | grep -c 'exceeds length limit'
  1000
  $ jq -r .outcomes.limit_path_length.reason "$TESTTMP/dry-run.json" | tail -n 1
  5 more rejections from this hook are not shown.
