# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#require slow
#debugruntest-compatible

Given a repository with three commits and master pointing at the head
  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo repo --hg
  created repo repo (id 1)
  $ testtool_drawdag -R repo <<'EOF'
  > A-B-C
  > # modify: A "foo/file.txt" "content_a"
  > # modify: B "foo/file.txt" "content_b"
  > # modify: C "bar/file.txt" "content_c"
  > # bookmark: C main
  > # bookmark: C master
  > EOF
  A=* (glob)
  B=* (glob)
  C=* (glob)

derive augmented manifests via the old path
  $ admin derived-data -R repo derive -T hg_augmented_manifests -B master

When verifying all 3 commits by explicit bookmark in batches of two
Then all selected commits validate successfully and progress is reported per batch
  $ admin --log-level INFO derived-data -R repo verify-aug-direct --bookmark main --last 3 --batch-size 2 --concurrency 1 && echo success || echo failure
  [INFO] verifying up to 3 changesets
  [INFO] progress: batch=1 size=2 processed=2 direct=2 full-v2-fallback=0
  [INFO] progress: batch=2 size=1 processed=3 direct=3 full-v2-fallback=0
  done: processed=3 direct=3 full-v2-fallback=0
  success

When verifying the first 2 commits using the default master bookmark in single-commit batches
Then the root-side commits validate successfully and the reusable start id is printed
  $ admin --log-level INFO derived-data -R repo verify-aug-direct --first 2 --batch-size 1 --concurrency 1 && echo success || echo failure
  start-id=* (glob)
  [INFO] verifying up to 2 changesets
  [INFO] progress: batch=1 size=1 processed=1 direct=1 full-v2-fallback=0
  [INFO] progress: batch=2 size=1 processed=2 direct=2 full-v2-fallback=0
  done: processed=2 direct=2 full-v2-fallback=0
  success

When verifying a single commit by end-id
Then the selected commit validates successfully
  $ admin --log-level INFO derived-data -R repo verify-aug-direct --end-id $B --last 1 && echo success || echo failure
  [INFO] verifying up to 1 changesets
  [INFO] progress: batch=1 size=1 processed=1 direct=1 full-v2-fallback=0
  done: processed=1 direct=1 full-v2-fallback=0
  success
