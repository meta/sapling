#require no-eden

`#include "path"` inlines another .t file at transform time. The path is
resolved relative to the including file, and the included commands run in
the same environment as the includer. Files that exist only to be
included are named `lib-*.t` by convention; runnable tests are `test-*.t`.
A `lib-*.t` fragment may still be run standalone if it is self-contained.

Shared setup in a lib file, used by a test:

  $ cat > lib-setup.t << 'EOF'
  > Setup shared by tests:
  >   $ echo setup > setup.txt
  >   $ export INCLUDED=from-lib
  >   $ echo $INCLUDED
  >   from-lib
  > EOF

  $ cat > test-include.t << 'EOF'
  > #include "lib-setup.t"
  > The setup ran in this test's environment:
  >   $ cat setup.txt
  >   setup
  >   $ echo $INCLUDED
  >   from-lib
  > EOF

  $ sl debugruntest test-include.t
  # Ran 1 tests, 0 skipped, 0 failed.

The lib file is self-contained, so it also passes standalone:

  $ sl debugruntest lib-setup.t
  # Ran 1 tests, 0 skipped, 0 failed.

Includes nest, and state carries through all levels:

  $ cat > lib-inner.t << 'EOF'
  >   $ echo inner > inner.txt
  > EOF

  $ cat > lib-outer.t << 'EOF'
  > #include "lib-inner.t"
  >   $ echo outer > outer.txt
  > EOF

  $ cat > test-nested-include.t << 'EOF'
  > #include "lib-outer.t"
  >   $ cat inner.txt outer.txt
  >   inner
  >   outer
  > EOF

  $ sl debugruntest test-nested-include.t
  # Ran 1 tests, 0 skipped, 0 failed.

A mismatch inside an included file is reported against the commands in
that file, and autofix edits the included file, not the includer:

  $ cat > lib-wrong.t << 'EOF'
  >   $ echo actual
  >   expected
  > EOF

  $ cat > test-include-wrong.t << 'EOF'
  > #include "lib-wrong.t"
  > EOF

  $ sl debugruntest -j1 test-include-wrong.t
  test-include-wrong.t -------------------------------------------------------* (glob)
     1 $ echo actual
      -expected
      +actual
  ...
  Failed 1 test (output mismatch):
    test-include-wrong.t
  
  # Ran 1 tests, 0 skipped, 1 failed.
  [1]

  $ sl debugruntest --fix test-include-wrong.t > /dev/null
  [1]

  $ cat lib-wrong.t
    $ echo actual
    actual

  $ sl debugruntest test-include-wrong.t
  # Ran 1 tests, 0 skipped, 0 failed.

Includes cannot escape the test directory:

  $ cat > test-include-escape.t << 'EOF'
  > #include "../outside.t"
  > EOF

  $ sl debugruntest test-include-escape.t 2>&1 | grep -o 'escapes the test root.*' | head -1
  escapes the test root directory* (glob)

A block with no expected output right before an include boundary keeps
its line numbers in its own file; --fix still edits only the lib file:

  $ cat > lib-boundary.t << 'EOF'
  >   $ echo actual
  >   expected
  > EOF

  $ cat > test-include-boundary.t << 'EOF'
  >   $ true
  > #include "lib-boundary.t"
  >   $ true
  > EOF

  $ sl debugruntest --fix test-include-boundary.t > /dev/null
  [1]

  $ cat lib-boundary.t
    $ echo actual
    actual

  $ cat test-include-boundary.t
    $ true
  #include "lib-boundary.t"
    $ true

Nested tests may share a setup from a parent directory when the runner
is given that directory as the test root:

  $ mkdir -p sub
  $ cat > sub/test-nested-root.t << 'EOF'
  > #include "../lib-setup.t"
  >   $ cat setup.txt
  >   setup
  > EOF

  $ sl debugruntest sub/test-nested-root.t > /dev/null
  [1]

  $ sl debugruntest --test-root . sub/test-nested-root.t
  # Ran 1 tests, 0 skipped, 0 failed.

A test run through a symlink, as a runner's flat directory of links does,
includes files next to the real test file:

  $ mkdir -p real/sub links
  $ cat > real/lib-real.t << 'EOF'
  >   $ echo from-real
  >   from-real
  > EOF
  $ cat > real/sub/test-linked.t << 'EOF'
  > #include "../lib-real.t"
  > EOF
  $ ln -s ../real/sub/test-linked.t links/test-linked.t
  $ sl debugruntest --test-root real links/test-linked.t
  # Ran 1 tests, 0 skipped, 0 failed.

A no-output command immediately before an include does not absorb the
included file's first lines as its expected output:

  $ cat > lib-first.t << 'EOF'
  >   $ echo in-lib
  >   in-lib
  > EOF

  $ cat > test-include-first.t << 'EOF'
  >   $ true
  > #include "lib-first.t"
  >   $ echo after
  >   after
  > EOF

  $ sl debugruntest test-include-first.t
  # Ran 1 tests, 0 skipped, 0 failed.

An included file that starts with an output-shaped line is rejected
against that file (the line is not silently absorbed as the expected
output of the includer's preceding command):

  $ cat > lib-orphan.t << 'EOF'
  >   orphaned output
  >   $ echo in-lib
  >   in-lib
  > EOF

  $ cat > test-include-orphan.t << 'EOF'
  >   $ true
  > #include "lib-orphan.t"
  > EOF

  $ sl debugruntest test-include-orphan.t 2>&1 | grep -o 'invalid indentation at .*lib-orphan.t:1' | head -1
  invalid indentation at *lib-orphan.t:1 (glob)

Include cycles are rejected:

  $ cat > lib-cycle-a.t << 'EOF'
  > #include "lib-cycle-b.t"
  > EOF

  $ cat > lib-cycle-b.t << 'EOF'
  > #include "lib-cycle-a.t"
  > EOF

  $ cat > test-include-cycle.t << 'EOF'
  > #include "lib-cycle-a.t"
  > EOF

  $ sl debugruntest test-include-cycle.t 2>&1 | grep -o '#include cycle: test.*' | head -1
  #include cycle: test-include-cycle.t -> lib-cycle-a.t -> lib-cycle-b.t -> lib-cycle-a.t

An included file need not end with a newline:

  $ printf '  $ echo no-newline\n  no-newline' > lib-no-newline.t

  $ cat > test-include-no-newline.t << 'EOF'
  > #include "lib-no-newline.t"
  >   $ echo after
  >   after
  > EOF

  $ sl debugruntest test-include-no-newline.t
  # Ran 1 tests, 0 skipped, 0 failed.

When several tests include one file, --fix edits its block once:

  $ cat > lib-shared-wrong.t << 'EOF'
  >   $ echo actual
  >   expected
  > EOF

  $ cat > test-shared-a.t << 'EOF'
  > #include "lib-shared-wrong.t"
  > EOF

  $ cat > test-shared-b.t << 'EOF'
  > #include "lib-shared-wrong.t"
  > EOF

  $ sl debugruntest --fix test-shared-a.t test-shared-b.t > /dev/null
  [1]

  $ cat lib-shared-wrong.t
    $ echo actual
    actual

A file included twice in a row is fixed at its own lines:

  $ cat > lib-twice.t << 'EOF'
  >   $ echo twice
  > EOF

  $ cat > test-include-twice.t << 'EOF'
  > #include "lib-twice.t"
  > #include "lib-twice.t"
  > EOF

  $ sl debugruntest --fix test-include-twice.t > /dev/null
  [1]

  $ cat lib-twice.t
    $ echo twice
    twice
