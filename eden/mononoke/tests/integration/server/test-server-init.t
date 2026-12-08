# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible

Set up a repo, and a disabled repo
  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo repo --hg
  created repo repo (id 1)
  $ monolode create-repo disabled_repo --hg
  created repo disabled_repo (id 2)
  $ monolode config set -R disabled_repo enabled=false
  set enabled in the RepoSpec for disabled_repo

Create a linear history and a merge
  $ testtool_drawdag -R repo --no-default-files <<'EOF'
  > a-b-c-newdir-modifyfile-rename
  > # modify: a "a" "\n"
  > # modify: b "a" "\n"
  > # modify: b "b" "\n"
  > # modify: c "a" "\n"
  > # modify: c "b" "\n"
  > # modify: c "c" "content\n"
  > # modify: newdir "a" "\n"
  > # modify: newdir "b" "\n"
  > # modify: newdir "c" "content\n"
  > # modify: newdir "dir/1" "1\n"
  > # modify: newdir "dir/2" "2\n"
  > # modify: modifyfile "a" "\n"
  > # modify: modifyfile "b" "\n"
  > # modify: modifyfile "c" "cc\n"
  > # modify: modifyfile "dir/1" "1\n"
  > # modify: modifyfile "dir/2" "2\n"
  > # copy: rename "dir/rename" "1\n" modifyfile "dir/1"
  > # delete: rename "dir/1"
  > # modify: rename "a" "\n"
  > # modify: rename "b" "\n"
  > # modify: rename "c" "cc\n"
  > # modify: rename "dir/2" "2\n"
  > # message: a "a"
  > # message: b "b"
  > # message: c "c"
  > # message: newdir "new directory"
  > # message: modifyfile "modify file"
  > # message: rename "rename"
  > # bookmark: rename other
  > EOF
  a=6a2ad26f394ca4d270bea9aa4ef57731a99a46057eb790789ff4eee79a7ba5f3
  b=a813a976d95b5674a7ccdf34c815a5a136ba67b9437feeccbefb4387ca3acefb
  c=f1fa7c6ecbeb4497745f10de2fb3c37d424f6ae3a0e204f5ac48aca61ea8ed9a
  modifyfile=f0f10d3a94843d1dcbcd170b4ead2e5da946d16020befc2a1549aa97d0ab32cc
  newdir=62651ea03b71d00067a442c8c11490eaaee62d81bfa4aeacb831be3d2c4abd7d
  rename=c6c8fe2b4788a2c4f851f333cf6bda1854622643db48960b6406eda3116d392e

  $ testtool_drawdag -R repo --no-default-files <<'EOF'
  > A-B-D
  > A-C-D
  > # modify: A "D" "x\n"
  > # modify: B "D" "1\n"
  > # modify: C "D" "2\n"
  > # modify: D "D" "1\n2\n"
  > # message: A "A"
  > # message: B "B"
  > # message: C "C"
  > # message: D "D"
  > # bookmark: D main
  > EOF
  A=c28cb6ca9425c818e0542de681d71608239dff255c35f7c00221e442d78606f2
  B=3554e5586aa62f5b9b6ce24ae0a0adcfb91eb253058eea80795b189602abbb4d
  C=722771c3b789544faf7a86626709ddd6fa0c450452cf6480441dfd1661aeddf4
  D=e75cd16fce5a00c2722a6d53bc57641a7bb36560d0978123d93f41fcd1b7a452

  $ monolode start slapi
  slapi server is up at * (pid *) (glob)

The server serves repo, but not the disabled repo
  $ SLAPI_PORT="$(monolode port slapi)"
  $ sslcurlas client0 -s "https://localhost:$SLAPI_PORT/edenapi/repo/capabilities"
  ["sapling-common","commit-graph-segments","commit-cloud"] (no-eol)
  $ sslcurlas client0 -s "https://localhost:$SLAPI_PORT/edenapi/disabled_repo/capabilities"
  {"message":"Repository not available on this server: disabled_repo","request_id":"*"} (no-eol) (glob)

Clone the repo, pulling both bookmarks
  $ sl clone -q mono:repo repo2
  $ cd repo2
  $ setconfig remotenames.selectivepulldefault=main,other
  $ sl pull -q
  $ HG_C_HASH=$(sl log -r 'desc(C) and ancestors(main)' -T '{node}')
  $ cd $TESTTMP

Pull one specific revision by hash into a clone that has nothing yet (it
follows no bookmark): it brings that commit and its ancestors only
  $ sl clone -q mono:repo repo3 --config remotenames.selectivepulldefault=none
  $ cd repo3
  $ sl pull -r $HG_C_HASH -q
  $ sl log -r 'all()' -T '{desc}\n'
  A
  C

  $ cd ../repo2

Verify the merge DAG was created correctly
  $ sl log -r 'ancestors(main)' --graph -T '{node|short} {desc}'
  @    028746d393f5 D
  ├─╮
  │ o  b0d80666c945 C
  │ │
  o │  40fd45cc2dd2 B
  ├─╯
  o  7459d653bda7 A

  $ sl log -r 'ancestors(other)' --graph  -T '{node|short} {desc}'
  o  280cea29404f rename
  │
  o  a1af22172c7e modify file
  │
  o  34ec82955987 new directory
  │
  o  635623e45e72 c
  │
  o  c79659601245 b
  │
  o  859ac8b08f08 a
  $ ls
  D
  $ sl up other -q
  $ ls
  a
  b
  c
  dir
  $ cat c
  cc
  $ sl up other -q
  $ sl log c -T '{node|short} {desc}\n'
  warning: file log can be slow on large repos - use -f to speed it up
  a1af22172c7e modify file
  635623e45e72 c
  $ cat dir/rename
  1
  $ cat dir/2
  2
  $ sl log dir/rename -f -T '{node|short} {desc}\n'
  280cea29404f rename
  34ec82955987 new directory
  $ sl st --change other -C
  A dir/rename
    dir/1
  R dir/1

  $ sl up -q main

Sort the output because it may be unpredictable because of the merge
  $ sl log D --follow -T '{node|short} {desc}\n' | sort
  028746d393f5 D
  40fd45cc2dd2 B
  7459d653bda7 A
  b0d80666c945 C

Clone the repo following both bookmarks, checking out `main`
  $ cd $TESTTMP
  $ sl clone -q mono:repo repo-streamclone --config remotenames.selectivepulldefault=main,other
