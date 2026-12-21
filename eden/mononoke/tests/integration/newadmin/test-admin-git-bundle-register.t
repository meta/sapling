# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible

  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo repo --git
  created repo repo (id 1)
  $ admin git-bundle inspect -R repo
  No bundle lists found for repo repo

Each registered bundle becomes the newest bundle list of the repo
  $ admin git-bundle register -R repo --handle "$TESTTMP/first.bundle" --fingerprint first
  Registered bundle $TESTTMP/first.bundle (fingerprint first) as bundle list 1 of repo repo
  $ admin git-bundle register -R repo --handle "$TESTTMP/second.bundle" --fingerprint second --generation-start-timestamp 1700000000
  Registered bundle $TESTTMP/second.bundle (fingerprint second) as bundle list 2 of repo repo

Registering the newest bundle again fails
  $ admin git-bundle register -R repo --handle "$TESTTMP/second.bundle" --fingerprint second
  Error: Bundle $TESTTMP/second.bundle (fingerprint second) is already the newest bundle list (2) of repo repo
  [1]

Bad values are rejected
  $ admin git-bundle register -R repo --handle "$TESTTMP/third.bundle" --fingerprint 'not=valid'
  error: invalid value 'not=valid' for '--fingerprint <FINGERPRINT>': the fingerprint may only contain letters, digits, `-` and `_`
  
  For more information, try '--help'.
  [2]
  $ admin git-bundle register -R repo --handle "" --fingerprint third
  error: invalid value '' for '--handle <HANDLE>': the handle must not be empty
  
  For more information, try '--help'.
  [2]
  $ admin git-bundle register -R repo --handle "$TESTTMP/third.bundle" --fingerprint third --generation-start-timestamp 99999999999
  error: invalid value '99999999999' for '--generation-start-timestamp <GENERATION_START_TIMESTAMP>': the timestamp 99999999999 is in the future
  
  For more information, try '--help'.
  [2]

Only the two registered bundles were recorded
  $ admin git-bundle inspect -R repo
  Available bundle lists for repo repo:
  Bundle list #2
    Contains 1 bundles:
      - Handle: $TESTTMP/second.bundle
        Fingerprint: second
        Order: 1
        Generation timestamp: 1700000000
  
  Bundle list #1
    Contains 1 bundles:
      - Handle: $TESTTMP/first.bundle
        Fingerprint: first
        Order: 1
        Generation timestamp: 0
