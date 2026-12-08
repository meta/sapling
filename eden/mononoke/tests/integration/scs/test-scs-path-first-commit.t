# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#require jq
#debugruntest-compatible

Set up a repo, start the servers and clone the repo
  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo repo --hg
  created repo repo (id 1)
  $ monolode start slapi
  slapi server is up at * (pid *) (glob)
  $ monolode start scs
  scs server is up at * (pid *) (glob)
  $ sl clone -q mono:repo repo
  $ cd repo

Helper for making a commit with a date: the first argument is both the commit
message and the name of the variable the commit hash is saved in.
  $ function commit() {
  >   sl commit -qAm $1 -d $2
  >   export COMMIT_$1="$(sl --debug id -i)"
  > }

Build a history where "foo" is added, modified, deleted, then re-added, and
"bar" is added once and never touched again.

  $ echo "1" > foo
  $ echo "1" > bar
  $ commit A "2020-01-01"

  $ echo "2" > foo
  $ commit B "2020-01-02"

  $ sl rm foo
  $ commit C "2020-01-03"

  $ echo "3" > foo
  $ commit D "2020-01-04"

Push the history to Mononoke
  $ sl push --to main --create -r "$COMMIT_D" -q

The first commit of "bar" is its original (and only) introduction in A.
(Fastlog is derived on demand by the first query below.)
  $ test "$(scsc path-first-commit --repo repo -i "$COMMIT_D" --path bar -S hg)" = "$COMMIT_A" && echo "bar first == A"
  bar first == A

"foo" is reported from its current contiguous history, i.e. the commit that
re-added it (D) after it was deleted in C (deletions are not followed).
  $ test "$(scsc path-first-commit --repo repo -i "$COMMIT_D" --path foo -S hg)" = "$COMMIT_D" && echo "foo first == D"
  foo first == D

JSON output exposes the resolved id under "ids".
  $ test "$(scsc path-first-commit --json --repo repo -i "$COMMIT_D" --path bar -S hg | jq -r .ids.hg)" = "$COMMIT_A" && echo "json bar == A"
  json bar == A

A path that has never existed is rejected with a clear error.
  $ scsc path-first-commit --repo repo -i "$COMMIT_D" --path nonexistent -S hg 2>&1 | grep -q "does not exist" && echo "missing path errors"
  missing path errors
