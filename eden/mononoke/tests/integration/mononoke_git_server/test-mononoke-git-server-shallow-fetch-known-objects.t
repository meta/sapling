# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible
#require git

# A depth-one checkout that moves its pinned commit, as `repo sync` does for a
# project with `clone-depth="1"`: `git fetch --depth=<n> origin <commit>` with
# the old pin as the only `have` and as a `shallow` line. The JustKnob
# `scm/mononoke:git_boundary_pruning_for_absolute_depth` controls if Mononoke
# leaves out the objects that the checkout has from the old pin.

  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo repo --git
  created repo repo (id 1)
  $ ORIGIN="$TESTTMP/origin"
  $ mkdir "$ORIGIN"
  $ cd "$ORIGIN"
  $ git init -q -b main
  $ git config uploadpack.allowAnySHA1InWant true
  $ git config uploadpack.allowFilter true
  $ printf 'content that never changes\n' > stable
  $ mkdir -p kept/deep
  $ printf 'kept\n' > kept/deep/file
  $ printf 'one\n' > changing
  $ printf 'moved\n' > before-move
  $ printf 'dropped\n' > dropped
  $ git add .
  $ git commit -qm pin1
# pin2 changes a file, adds a file and removes a file.
  $ printf 'two\n' > changing
  $ printf 'added\n' > added
  $ git rm -q dropped
  $ git add .
  $ git commit -qm pin2
# pin3 adds a directory, changes only the mode of a file and moves a file.
  $ mkdir fresh
  $ printf 'fresh\n' > fresh/file
  $ chmod +x stable
  $ git mv before-move after-move
  $ printf 'three\n' > changing
  $ git add .
  $ git commit -qm pin3
  $ printf 'four\n' > changing
  $ git commit -qam pin4
  $ printf 'five\n' > changing
  $ git commit -qam pin5
  $ printf 'six\n' > changing
  $ git commit -qam pin6
# An unrelated history that holds the same unchanged content.
  $ git checkout -q --orphan other
  $ git rm -rqf .
  $ printf 'content that never changes\n' > stable
  $ printf 'other\n' > only-here
  $ git add .
  $ git commit -qm other
  $ git checkout -q main
  $ PIN1=$(git rev-parse main~5)
  $ PIN2=$(git rev-parse main~4)
  $ PIN3=$(git rev-parse main~3)
  $ PIN5=$(git rev-parse main~1)
  $ PIN6=$(git rev-parse main)
  $ OTHER=$(git rev-parse other)
  $ git branch pin1 "$PIN1"

  $ cd "$TESTTMP"
  $ gitimport -R repo --log-level WARN "$ORIGIN" --generate-bookmarks full-repo
  $ monolode start git
  git server is up at * (pid *) (glob)

# The objects in the packs of the latest fetch. Each fetch keeps its pack.
  $ sent_objects () {
  >   for idx in $1/.git/objects/pack/*.idx; do
  >     if ! grep -q "^$idx\$" "$1.packs"; then git show-index < "$idx"; fi
  >   done | grep -o -E '[0-9a-f]{40}' | sort -u
  >   printf '%s\n' $1/.git/objects/pack/*.idx > "$1.packs"
  > }
  $ all_objects () {
  >   git -C "$1" cat-file --batch-all-objects --batch-check='%(objectname)'
  > }
# Hold the pinned commit in one ref and no other, as `repo` does.
  $ pin () {
  >   git -C "$1" update-ref refs/remotes/m/pin "$2" || return 1
  >   git -C "$1" checkout -q -f --detach "$2" || return 1
  > }
# Make a native and a Mononoke checkout of pin1 in a new directory, and go there.
  $ new_checkouts () {
  >   cd "$TESTTMP" || return 1
  >   mkdir "$1" || return 1
  >   git clone -q --no-checkout --no-tags --depth=1 --branch pin1 "file://$ORIGIN" "$1/native" || return 1
  >   monolode clone repo "$1/mono" -- --no-checkout --no-tags --depth=1 --branch pin1 2>/dev/null || return 1
  >   cd "$1" || return 1
  >   for repo in native mono; do
  >     git -C "$repo" config gc.auto 0
  >     git -C "$repo" config maintenance.auto false
  >     git -C "$repo" config fetch.unpackLimit 1
  >     pin "$repo" "$PIN1"
  >     git -C "$repo" branch -q -D pin1
  >     git -C "$repo" update-ref -d refs/remotes/origin/pin1
  >     git -C "$repo" for-each-ref --format="$repo: %(refname)"
  >     touch "$repo.packs"
  >     sent_objects "$repo" > /dev/null
  >   done
  > }

# Move the pin in the native and in the Mononoke checkout. The two must get the
# same new objects, the same history and the same shallow boundary, and each
# must have a complete checkout of the new pin.
  $ move_pin () {
  >   label="$1"
  >   rev="$2"
  >   shift 2
  >   for repo in native mono; do
  >     all_objects "$repo" > "$repo.before"
  >     git -C "$repo" fetch -q --no-tags "$@" origin "$rev" 2>/dev/null || return 1
  >     pin "$repo" "$rev" || return 1
  >     sent_objects "$repo" > "$repo.sent"
  >     all_objects "$repo" > "$repo.after"
  >     diff -u "$repo.before" "$repo.after" | grep -o -E '^\+[0-9a-f]{40}' > "$repo.new"
  >     git -C "$repo" fsck --strict > /dev/null 2>&1 || return 1
  >     if git -C "$repo" status --porcelain | grep -q .; then return 1; fi
  >     git -C "$repo" ls-tree -r HEAD > "$repo.tree"
  >     git -C "$repo" rev-list --parents HEAD > "$repo.graph"
  >     sort "$repo/.git/shallow" > "$repo.shallow"
  >   done
  >   git -C "$ORIGIN" ls-tree -r "$rev" > origin.tree
  >   diff origin.tree mono.tree || return 1
  >   diff native.new mono.new || return 1
  >   diff native.graph mono.graph || return 1
  >   diff native.shallow mono.shallow || return 1
  >   echo "$label: $(wc -l < mono.new) new objects, Mononoke sent $(wc -l < mono.sent)"
  > }

# The JustKnob is off, which is the default. In each case with one `have`,
# Mononoke sends all objects of the boundary commit, also those that the
# checkout has from the old pin.
  $ new_checkouts knob-off
  native: refs/remotes/m/pin
  mono: refs/remotes/m/pin

# One shallow commit at the client: a changed, an added and a removed file.
  $ move_pin "pin1 to pin2" "$PIN2" --depth=1
  pin1 to pin2: 4 new objects, Mononoke sent 9

# Two shallow commits at the client: a new directory, a mode change and a move.
  $ move_pin "pin2 to pin3" "$PIN3" --depth=1
  pin2 to pin3: 5 new objects, Mononoke sent 11

# Depth two: the boundary commit is the parent of the new pin.
  $ move_pin "pin3 to pin5" "$PIN5" --depth=2
  pin3 to pin5: 6 new objects, Mononoke sent 14

# The checkout now sends two `have` lines: the pin and its parent.
  $ move_pin "pin5 to pin6" "$PIN6" --depth=1
  pin5 to pin6: 3 new objects, Mononoke sent 11

# The new pin has no common history with the old pin.
  $ move_pin "pin6 to other" "$OTHER" --depth=1
  pin6 to other: 3 new objects, Mononoke sent 4

# With the JustKnob on, Mononoke sends only the new objects in each case with
# one `have`.
  $ cd "$TESTTMP"
  $ monolode knobs set scm/mononoke:git_boundary_pruning_for_absolute_depth true --wait
  set scm/mononoke:git_boundary_pruning_for_absolute_depth (bools)
  git: reloaded knobs
  $ new_checkouts knob-on
  native: refs/remotes/m/pin
  mono: refs/remotes/m/pin
  $ move_pin "pin1 to pin2" "$PIN2" --depth=1
  pin1 to pin2: 4 new objects, Mononoke sent 4
# Mononoke compares the two trees by path, so it sends the moved blob again.
  $ move_pin "pin2 to pin3" "$PIN3" --depth=1
  pin2 to pin3: 5 new objects, Mononoke sent 6
  $ move_pin "pin3 to pin5" "$PIN5" --depth=2
  pin3 to pin5: 6 new objects, Mononoke sent 6
# Two `have` lines: Mononoke sends the full snapshot of the new pin.
  $ move_pin "pin5 to pin6" "$PIN6" --depth=1
  pin5 to pin6: 3 new objects, Mononoke sent 11
  $ move_pin "pin6 to other" "$OTHER" --depth=1
  pin6 to other: 3 new objects, Mononoke sent 3

# A blobless client can drop its filter for one fetch without hydrating its
# old pin. The request looks like a normal shallow fetch to the server; Git
# can still lazily fetch omitted objects from the promisor remote.
  $ cd "$TESTTMP"
  $ git clone -q --no-checkout --no-tags --depth=1 --branch pin1 --filter=blob:none "file://$ORIGIN" partial-native
  $ monolode clone repo partial-mono -- --no-checkout --no-tags --depth=1 --branch pin1 --filter=blob:none 2>/dev/null
  $ STABLE=$(git -C "$ORIGIN" rev-parse "$PIN2:stable")
  $ for repo in partial-native partial-mono; do
  >   if GIT_NO_LAZY_FETCH=1 git -C "$repo" cat-file -e "$STABLE" 2>/dev/null; then exit 1; fi
  >   GIT_TRACE_PACKET="$TESTTMP/$repo.filtered" git -C "$repo" fetch -q --no-tags --depth=1 origin "$PIN2" 2>"$repo.stderr" || { cat "$repo.stderr"; exit 1; }
  >   grep -q '> filter blob:none' "$repo.filtered" || exit 1
  >   if GIT_NO_LAZY_FETCH=1 git -C "$repo" cat-file -e "$STABLE" 2>/dev/null; then exit 1; fi
  >   GIT_TRACE_PACKET="$TESTTMP/$repo.unfiltered" git -C "$repo" fetch -q --no-tags --depth=1 --no-filter origin "$PIN3" 2>"$repo.stderr" || { cat "$repo.stderr"; exit 1; }
  >   test "$(grep -o -E '> have [0-9a-f]{40}' "$repo.unfiltered" | sort -u)" = "> have $PIN1" || exit 1
  >   if grep -q '> filter ' "$repo.unfiltered"; then exit 1; fi
  >   git -C "$repo" cat-file blob "$STABLE" 2>"$repo.stderr" || { cat "$repo.stderr"; exit 1; }
  >   git -C "$repo" ls-tree -r FETCH_HEAD > "$repo.tree" || exit 1
  >   git -C "$repo" rev-list --parents FETCH_HEAD > "$repo.graph" || exit 1
  >   sort "$repo/.git/shallow" > "$repo.shallow" || exit 1
  > done
  content that never changes
  content that never changes
  $ diff partial-native.tree partial-mono.tree
  $ diff partial-native.graph partial-mono.graph
  $ diff partial-native.shallow partial-mono.shallow

# The target is already shallow, but the clone still lacks an unchanged blob.
# --refetch sends no haves and must not prune its already-known boundary.
  $ KEPT=$(git -C "$ORIGIN" rev-parse "$PIN3:kept/deep/file")
  $ if GIT_NO_LAZY_FETCH=1 git -C partial-mono cat-file -e "$KEPT" 2>/dev/null; then exit 1; fi
  $ GIT_TRACE_PACKET="$TESTTMP/refetch.trace" git -C partial-mono fetch -q --no-tags --depth=1 --refetch --no-filter origin "$PIN3" 2>refetch.stderr || { cat refetch.stderr; exit 1; }
  $ grep -q "> shallow $PIN3" refetch.trace
  $ if grep -E -q '> (have|filter) ' refetch.trace; then exit 1; fi
  $ git -C partial-mono rev-list --objects --missing=print FETCH_HEAD > refetch.objects
  $ if grep -q '^[?]' refetch.objects; then grep '^[?]' refetch.objects; exit 1; fi
  $ git -C partial-mono fsck --strict --no-dangling
