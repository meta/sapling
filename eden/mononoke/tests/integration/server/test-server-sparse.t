# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible

  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo repo --hg
  created repo repo (id 1)
  $ testtool_drawdag --print-hg-hashes -R repo --derive-all --no-default-files <<EOF
  > A-B-C
  > # modify: A "a" "file_content"
  > # modify: B "b" "file_content"
  > # modify: C "c" "file_content"
  > # bookmark: C main
  > EOF
  A=06e03b1b8f6dd9f3a5868cb5197ebf3ed8812ed3
  B=f9a27f526038f019dce279a56566b848ade238d2
  C=ebf6f9404607c1addccefe62e8ed8febc2865958
  $ monolode start slapi
  slapi server is up at * (pid *) (glob)

Clone the repo and enable a sparse profile on top of main
  $ enable sparse
  $ sl clone -q mono:repo repo2
  $ cd repo2
  $ cat >> .hgsparse_profile <<EOF
  > [include]
  > foo
  > EOF
  $ sl commit -Aqm 'Add sparse profile'
  $ ls
  a
  b
  c
  $ sl sparse enable .hgsparse_profile
  $ ls
  $ sl up null
  0 files updated, 0 files merged, 4 files removed, 0 files unresolved
