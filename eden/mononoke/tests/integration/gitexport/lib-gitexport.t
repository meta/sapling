# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

Shared setup for gitexport tests: a local deployment with one Mercurial
repo, repo. Tests draw its history with main as the head, export paths
with `export_paths` and print what reached the git bundle with
`exported_history`.

  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo repo --hg
  created repo repo (id 1)
  $ GIT_BUNDLE_OUTPUT="$TESTTMP/git_bundle"
  $ export_paths() {
  >   gitexport -R repo -o "$GIT_BUNDLE_OUTPUT" "$@"
  > }
  $ exported_history() {
  >   git clone -q "$GIT_BUNDLE_OUTPUT" "$TESTTMP/git_repo"
  >   git -C "$TESTTMP/git_repo" log --stat --format=%s
  >   rm -rf "$GIT_BUNDLE_OUTPUT" "$TESTTMP/git_repo"
  > }
