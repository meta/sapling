# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible

setup configuration
  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo repo --hg
  created repo repo (id 1)

show with nothing enabled yet
  $ admin derived-data enabled-types show -R repo
  No derived data types enabled for repo 1

set requires the safety flag
  $ admin derived-data enabled-types set -R repo -T unodes
  Error: marking a derived data type enabled writes config-like state that gates derivation.
  If you still want to proceed, re-run the 'set' command with '--i-know-what-i-am-doing' flag to unblock.
  [1]

set a type enabled for the repo
  $ admin derived-data enabled-types set -R repo -T unodes --i-know-what-i-am-doing

show now lists the enabled type
  $ admin derived-data enabled-types show -R repo
  unodes

list --type shows the repo row (with the campaign id NULL for a manual poke)
  $ admin derived-data enabled-types list -R repo -T unodes
  +---------+-------------------+-----------------+
  | Repo ID | Derived Data Type | Root Request ID |
  +---------+-------------------+-----------------+
  | 1       | unodes            | NULL            |
  +---------+-------------------+-----------------+

set the same type again is idempotent (no error)
  $ admin derived-data enabled-types set -R repo -T unodes --i-know-what-i-am-doing

show still returns exactly one type
  $ admin derived-data enabled-types show -R repo
  unodes

setting a second type with a campaign id records it and shows both
  $ admin derived-data enabled-types set -R repo -T fsnodes --root-request-id 42 --i-know-what-i-am-doing
  $ admin derived-data enabled-types show -R repo
  fsnodes
  unodes

list without a type filter shows both rows across the repo
  $ admin derived-data enabled-types list -R repo
  +---------+-------------------+-----------------+
  | Repo ID | Derived Data Type | Root Request ID |
  +---------+-------------------+-----------------+
  | 1       | fsnodes           | 42              |
  +---------+-------------------+-----------------+
  | 1       | unodes            | NULL            |
  +---------+-------------------+-----------------+

list without -R reaches the table through the configured repo with the lowest id
  $ admin derived-data enabled-types list
  +---------+-------------------+-----------------+
  | Repo ID | Derived Data Type | Root Request ID |
  +---------+-------------------+-----------------+
  | 1       | fsnodes           | 42              |
  +---------+-------------------+-----------------+
  | 1       | unodes            | NULL            |
  +---------+-------------------+-----------------+

unset requires the safety flag
  $ admin derived-data enabled-types unset -R repo -T unodes
  Error: marking a derived data type disabled writes config-like state that gates derivation.
  If you still want to proceed, re-run the 'unset' command with '--i-know-what-i-am-doing' flag to unblock.
  [1]

unset a currently-enabled type
  $ admin derived-data enabled-types unset -R repo -T unodes --i-know-what-i-am-doing

show confirms the type is gone but the other remains
  $ admin derived-data enabled-types show -R repo
  fsnodes

unset the same type again is idempotent (no error)
  $ admin derived-data enabled-types unset -R repo -T unodes --i-know-what-i-am-doing

list confirms only the remaining row is present
  $ admin derived-data enabled-types list -R repo
  +---------+-------------------+-----------------+
  | Repo ID | Derived Data Type | Root Request ID |
  +---------+-------------------+-----------------+
  | 1       | fsnodes           | 42              |
  +---------+-------------------+-----------------+
