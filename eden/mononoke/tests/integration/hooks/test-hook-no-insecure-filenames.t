# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible

  $ export LC_ALL=en_US.UTF-8 LANG=en_US.UTF-8 LANGUAGE=en_US.UTF-8

#include "lib-hook-repo.t"

  $ monolode config set -R repo \
  >   'repo_config.hook_definitions={
  >     "no_insecure_filenames": {"bypasses": [{"pushvar": "TEST_ONLY_ALLOW_INSECURE_FILENAMES=true"}]}
  >   }' \
  >   'repo_config.bookmark_rules={"main": {"includes": [{"name": "main"}], "hooks": {"no_insecure_filenames": true}}}'
  set repo_config.hook_definitions in the RepoSpec for repo
  set repo_config.bookmark_rules in the RepoSpec for repo

#include "lib-hook-client.t"

Add a .hg(sub|tags|substate) file
  $ sl up -q "min(all())"
  $ echo "bad" > .hgtags
  $ sl ci -Aqm failure
  $ sl push -r . --to main
  pushing rev 448afa68ffb8 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, 448afa68ffb8] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    no_insecure_filenames for 70e4193f8025a244c0acfe1431c174ac72632f38e74bd490dd562c3a26a99ba9: ABORT: Illegal filename: ".hgtags"
  [255]

Add a legitimate file with hg in its name
  $ sl up -q "min(all())"
  $ echo "good" > .hgsubstatefoo
  $ sl ci -Aqm good
  $ sl push -r . --to main
  pushing rev e7a8c022dfae to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, e7a8c022dfae] (1 commit) to remote bookmark main
  2 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to 99e7e737b669

Add a dir with a naughty .Git directory inside
  $ sl up -q "min(all())"
  $ mkdir -p test/.Git/
  $ echo "bad" > test/.Git/test.py
  $ sl ci -Aqm failure
  $ sl push -r . --to main
  pushing rev ebe6271ae0b5 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 3 trees for upload
  edenapi: uploaded 3 trees
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, ebe6271ae0b5] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    no_insecure_filenames for bb5a8ef3e8c6b6016482eba5d53888026723cfbdaf77cb501e322fa367d78ed8: ABORT: Illegal insecure name: "test/.Git/test.py"
  [255]

Add a dir with a naughty .git directory inside (use testtool_drawdag since Sapling client rejects .git paths)
  $ testtool_drawdag -R repo --no-default-files --print-hg-hashes <<EOF
  > BASE-D
  > # exists: BASE $C
  > # modify: D "test/.git/test.py" "bad"
  > EOF
  BASE=0a489c6e2d2c0f6ce003227d417750ef20fe4afb
  D=7245435095ed305cb844df9b1b831bf2f440cf5d

  $ sl pull -q -r $D
  $ sl push -r $D --to main
  pushing rev 7245435095ed to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  pushrebasing stack (0a489c6e2d2c, 7245435095ed] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    no_insecure_filenames for 3d3430683497d131a177022add2ddc4121efbb1b33a5831118a068e9c762511e: ABORT: Illegal insecure name: "test/.git/test.py"
  [255]

Add a dir with a naughty .git directory inside that includes a ~1
  $ sl up -q "min(all())"
  $ mkdir -p test/.Git~1/
  $ echo "bad" > test/.Git~1/test.py
  $ sl ci -Aqm failure
  $ sl push -r . --to main
  pushing rev b96385640c60 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 2 trees for upload
  edenapi: uploaded 2 trees
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, b96385640c60] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    no_insecure_filenames for 7e20320b7c702c3e7166776c98e9456b8dc5573ba1804c1f05418d5c76d76b2b: ABORT: Illegal insecure name: "test/.Git~1/test.py"
  [255]

Add a dir with a naughty .git directory inside that includes a ~1234
  $ sl up -q "min(all())"
  $ mkdir -p test/.Git~1234/test
  $ echo "bad" > test/.Git~1234/test/test.py
  $ sl ci -Aqm failure
  $ sl push -r . --to main
  pushing rev b3272e728d01 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 3 trees for upload
  edenapi: uploaded 3 trees
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, b3272e728d01] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    no_insecure_filenames for 986f54af3b83d4dfc8e1e68f8312797aee89bf34636ca7881bfca648417a2303: ABORT: Illegal insecure name: "test/.Git~1234/test/test.py"
  [255]

Add a bad dir
  $ sl up -q "min(all())"
  $ mkdir -p dir1/.Git8B6C~2
  $ echo "bad" > dir1/.Git8B6C~2/file1
  $ sl ci -Aqm failure
  $ sl push -r . --to main
  pushing rev 1042a7c7a32b to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 3 trees for upload
  edenapi: uploaded 3 trees
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, 1042a7c7a32b] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    no_insecure_filenames for 2078607be51db59d5c45fdc2277c619d4eba6526fbba416a6ea037d2daa415fd: ABORT: Illegal insecure name: "dir1/.Git8B6C~2/file1"
  [255]

Add a dir with a naughty .git directory inside that includes 2 ~1
  $ sl up -q "min(all())"
  $ mkdir -p test~1/.Git~1/test
  $ echo "bad" > test~1/.Git~1/test/test.py
  $ sl ci -Aqm failure
  $ sl push -r . --to main
  pushing rev 9d9c01a3e22f to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 2 trees for upload
  edenapi: uploaded 2 trees
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, 9d9c01a3e22f] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    no_insecure_filenames for aadcae0d663efb8d1929791f284b509fd7c354e06038c5e832ba803bbae1fa04: ABORT: Illegal insecure name: "test~1/.Git~1/test/test.py"
  [255]

Add a dir with a naughty .Sl directory inside
  $ hg up -q "min(all())"
  $ mkdir -p test/.Sl/
  $ echo "bad" > test/.Sl/config
  $ hg ci -Aqm failure
  $ hg push -r . --to master_bookmark
  pushing rev 70ef96447fec to destination mono:repo bookmark master_bookmark
  searching for changes
  remote: Command failed
  remote:   Error:
  remote:     hooks failed:
  remote:     no_insecure_filenames for 70ef96447fec2c12b72aeb869409c849608a4c75: ABORT: Illegal insecure name: "test/.Sl/config"
  abort: unexpected EOL, expected netstring digit
  [255]

Add a dir with a .eden directory inside
  $ hg up -q "min(all())"
  $ mkdir -p test/.eden/
  $ echo "bad" > test/.eden/socket
  $ hg ci -Aqm failure
  $ hg push -r . --to master_bookmark
  pushing rev 9d7069918cd7 to destination mono:repo bookmark master_bookmark
  searching for changes
  remote: Command failed
  remote:   Error:
  remote:     hooks failed:
  remote:     no_insecure_filenames for 9d7069918cd78e9df42aadf0d01b72054743fa4f: ABORT: Illegal insecure name: "test/.eden/socket"
  abort: unexpected EOL, expected netstring digit
  [255]

Add a dir named like the Windows short name of .sl
  $ hg up -q "min(all())"
  $ mkdir -p test/SL~1/
  $ echo "bad" > test/SL~1/config
  $ hg ci -Aqm failure
  $ hg push -r . --to master_bookmark
  pushing rev 67f8e2d1e6d5 to destination mono:repo bookmark master_bookmark
  searching for changes
  remote: Command failed
  remote:   Error:
  remote:     hooks failed:
  remote:     no_insecure_filenames for 67f8e2d1e6d5ed23841236f5aac889b54b768517: ABORT: Illegal insecure name: "test/SL~1/config"
  abort: unexpected EOL, expected netstring digit
  [255]

Add a dir whose name case-folds to .sl
  $ hg up -q "min(all())"
  $ long_s=$(printf "\xc5\xbf")
  $ mkdir -p "test/.${long_s}l/"
  $ echo "bad" > "test/.${long_s}l/config"
  $ hg ci -Aqm failure
  $ hg push -r . --to master_bookmark
  pushing rev 76f26d54ce2a to destination mono:repo bookmark master_bookmark
  searching for changes
  remote: Command failed
  remote:   Error:
  remote:     hooks failed:
  remote:     no_insecure_filenames for 76f26d54ce2ad30fc2e8708bee9becc1933572cb: ABORT: Illegal insecure name: "test/.ſl/config"
  abort: unexpected EOL, expected netstring digit
  [255]

Add a legitimate dir that ends with sl~1
  $ hg up -q "min(all())"
  $ mkdir -p test/xsl~1/
  $ echo "good" > test/xsl~1/test.py
  $ hg ci -Aqm good
  $ hg push -r . --to master_bookmark
  pushing rev 7d09e0f4c30d to destination mono:repo bookmark master_bookmark
  searching for changes
  adding changesets
  adding manifests
  adding file changes
  updating bookmark master_bookmark

Add a legitimate file with eden in its name
  $ hg up -q "min(all())"
  $ echo "good" > .eden-redirections
  $ hg ci -Aqm good
  $ hg push -r . --to master_bookmark
  pushing rev 8bec6cd96539 to destination mono:repo bookmark master_bookmark
  searching for changes
  adding changesets
  adding manifests
  adding file changes
  updating bookmark master_bookmark

Add a legitimate dir with git in its name
  $ sl up -q "min(all())"
  $ mkdir -p test/git/
  $ echo "good" > test/git/test.py
  $ sl ci -Aqm good
  $ sl push -r . --to main
  pushing rev 9c9e2f225bd8 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 3 trees for upload
  edenapi: uploaded 3 trees
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, 9c9e2f225bd8] (1 commit) to remote bookmark main
  3 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to 8b5191254033

Add a legitimate dir with jgit in its name
  $ sl up -q "min(all())"
  $ echo "good" > jgit
  $ sl ci -Aqm good
  $ sl push -r . --to main
  pushing rev 6aa1c965bdf6 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, 6aa1c965bdf6] (1 commit) to remote bookmark main
  4 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to 1793d09e26d5

Add a legitimate dir with xGit in its name
  $ sl up -q "min(all())"
  $ mkdir -p test/xGit/
  $ echo "good" > test/xGit/test.py
  $ sl ci -Aqm good
  $ sl push -r . --to main
  pushing rev 6fcb3bd41475 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 2 trees for upload
  edenapi: uploaded 2 trees
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, 6fcb3bd41475] (1 commit) to remote bookmark main
  5 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to 9ec8762ce3b9

Add a file with an ignorable unicode char in it
  $ sl up -q "min(all())"
  $ mkdir -p test
  >>> open("test/.git\u200c", "w").write("bad\n") and None
  $ sl ci -Aqm failure
  $ sl push -r . --to main
  pushing rev 3396def5223f to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 2 trees for upload
  edenapi: uploaded 2 trees
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, 3396def5223f] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    no_insecure_filenames for 2d0cf4f6517e63a622b3f99f9c7381e59d1ca1f0e9caba4b016207ccc2b06535: ABORT: Illegal insecure name: "test/.git\u{200c}"
  [255]


Insecure filenames can be deleted.
Add a normally prohibited filename with the bypass pushvar,
  $ sl up -q "min(all())"
  $ echo "bad" > .hgtags
  $ sl ci -Aqm insequre_filename
  $ sl push -qr . --to main --pushvars TEST_ONLY_ALLOW_INSECURE_FILENAMES=true

then delete it without the pushvar.
  $ sl up -q main
  $ sl rm .hgtags
  $ sl ci -qm "remove tags"
  $ sl push -qr . --to main
