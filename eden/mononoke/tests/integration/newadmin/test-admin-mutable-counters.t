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

Validate if we can create new mutable counters
  $ admin mutable-counters -R repo set foo 7
  Value of foo in repo repo(Id: 1) set to 7
  $ admin mutable-counters -R repo set bar 9
  Value of bar in repo repo(Id: 1) set to 9

Validate if we can update an existing counter
  $ admin mutable-counters -R repo set foo 10 --prev-value 7
  Value of foo in repo repo(Id: 1) set to 10

Validate if we get an error trying to update an existing counter with incorrect previous value
  $ admin mutable-counters -R repo set foo 12 --prev-value 8
  Error: Value of foo in repo repo(Id: 1) was NOT set to 12. The previous value of the counter did not match Some(8)
  [1]

Validate if all the new added counters are present
  $ admin mutable-counters -R repo list
  bar                           =9
  foo                           =10
  $ admin mutable-counters -R repo get bar
  Some(9)
  $ admin mutable-counters -R repo get baz
  None
