# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

A hook with the `prerequisite` option runs before the other hooks. When it
rejects a commit, the other hooks skip that commit, on a push and in a dry
run. A log-only prerequisite, or one whose bypass the pusher uses, stops
nothing.

  $ . "${TEST_FIXTURES}/library.sh"
  $ NOCOMMIT="@""nocommit"
  $ hook_test_setup \
  > size <(
  >   cat <<CONF
  > implementation="limit_commit_size"
  > prerequisite=true
  > bypass_commit_string="@allow-big"
  > config_json='''{
  >   "changed_files_limit": 3,
  >   "too_many_files_message": "Too many files: \${count} > \${limit}.",
  >   "too_large_message": "Too large: \${size} > \${limit}."
  > }'''
  > CONF
  > ) \
  > message <(
  >   cat <<CONF
  > implementation="block_commit_message_pattern"
  > prerequisite=true
  > log_only=true
  > config_json='''{
  >   "pattern": "([@]nocommit)",
  >   "message": "Message contains nocommit marker"
  > }'''
  > CONF
  > ) \
  > paths <(
  >   cat <<CONF
  > implementation="limit_path_length"
  > config_json='''{
  >   "length_limit": 5
  > }'''
  > CONF
  > )

Too many files, all with long paths: the size prerequisite rejects the commit
and the path hook doesn't check it
  $ hg up -q "min(all())"
  $ for x in 1 2 3 4; do echo $x > longfile$x; done
  $ hg ci -Aqm "four files"
  $ TOO_BIG=$(hg log -r . -T '{node}')
  $ hg push -r . --to master_bookmark
  pushing rev dee092bb0203 to destination mono:repo bookmark master_bookmark
  searching for changes
  remote: Command failed
  remote:   Error:
  remote:     hooks failed:
  remote:     size for dee092bb020365bd1c5e3a8e4628ee2d0ae8e60e: Too many files: 4 > 3.
  abort: unexpected EOL, expected netstring digit
  [255]
  $ jq < $TESTTMP/hooks-scuba.json -c 'select(.normal.failed_prerequisite != null) | [.normal.hook, .normal.outcome, .normal.failed_prerequisite]'
  ["paths","skipped","size"]

The size prerequisite's bypass lets the path hook run
  $ hg up -q "min(all())"
  $ for x in 1 2 3 4; do echo $x > longfile$x; done
  $ hg ci -Aqm "four files @allow-big"
  $ BYPASSED=$(hg log -r . -T '{node}')
  $ hg push -r . --to master_bookmark 2>&1 | grep 'paths for' | sort
  remote:     paths for 68d5cec47419067a339675e6db73bb0df3798b1f: Path length for 'longfile1' (9) exceeds length limit (>= 5)
  remote:     paths for 68d5cec47419067a339675e6db73bb0df3798b1f: Path length for 'longfile2' (9) exceeds length limit (>= 5)
  remote:     paths for 68d5cec47419067a339675e6db73bb0df3798b1f: Path length for 'longfile3' (9) exceeds length limit (>= 5)
  remote:     paths for 68d5cec47419067a339675e6db73bb0df3798b1f: Path length for 'longfile4' (9) exceeds length limit (>= 5)

The log-only prerequisite rejects the message, but only the path hook stops the
push
  $ hg up -q "min(all())"
  $ echo 1 > longfile1
  $ hg ci -Aqm "one file ${NOCOMMIT}"
  $ MARKED=$(hg log -r . -T '{node}')
  $ hg push -r . --to master_bookmark 2>&1 | grep 'hooks failed' -A 2
  remote:     hooks failed:
  remote:     paths for 9db1205cbb09099536a1ac8b921b55d6461c4ad6: Path length for 'longfile1' (9) exceeds length limit (>= 5)
  abort: unexpected EOL, expected netstring digit

The dry run gives the same verdicts. The path hook isn't listed for the
too-big commit, because it didn't run.
  $ start_and_wait_for_scs_server
  $ scsc run-hooks -R repo -i "$TOO_BIG" --to master_bookmark
  Hook outcomes when dry-run landing commit id 'dee092bb020365bd1c5e3a8e4628ee2d0ae8e60e' to bookmark master_bookmark:
  
  message => ACCEPTED
  size => REJECTED: Too many files: 4 > 3.
  $ scsc --json run-hooks -R repo -i "$BYPASSED" --to master_bookmark | jq -S .outcomes
  {
    "message": {
      "status": "Accepted"
    },
    "paths": {
      "reason": "Path length for 'longfile1' (9) exceeds length limit (>= 5)\nPath length for 'longfile2' (9) exceeds length limit (>= 5)\nPath length for 'longfile3' (9) exceeds length limit (>= 5)\nPath length for 'longfile4' (9) exceeds length limit (>= 5)",
      "status": "Rejected"
    }
  }
  $ scsc --json run-hooks -R repo -i "$MARKED" --to master_bookmark --include-log-only-rejections | jq -S .outcomes
  {
    "message": {
      "reason": "Message contains nocommit marker",
      "status": "Rejected"
    },
    "paths": {
      "reason": "Path length for 'longfile1' (9) exceeds length limit (>= 5)",
      "status": "Rejected"
    },
    "size": {
      "status": "Accepted"
    }
  }
