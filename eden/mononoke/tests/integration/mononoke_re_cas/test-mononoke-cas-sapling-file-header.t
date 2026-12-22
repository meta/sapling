# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

Sapling fetches file content from CAS and rebuilds the hg blob from that
content plus the header in the file's aux data, which comes from tree child
metadata. For a filenode minted by an octopus merge, that header must include
the escape block "\x01\n\x01\n" when the content starts with "\x01\n".

  $ . "${TEST_FIXTURES}/library.sh"
  $ setup_common_config "blob_files"
  $ export CAS_STORE_PATH="$TESTTMP"
  $ cd $TESTTMP

M's p1 (A) and p2 (B) don't have f, and its step-parents C and D have the same
content in f with different filenodes, so deriving M's augmented manifest from
the bonsai changeset mints a filenode for f.
  $ testtool_drawdag -R repo --no-default-files <<'EOF'
  >    M
  >   /|\
  >  A | D
  >   / \ \
  >  B   C E
  > # modify: C f "\x01\nnot a header\n\x01\nreal data\n"
  > # modify: E f "old\n"
  > # modify: D f "\x01\nnot a header\n\x01\nreal data\n"
  > # bookmark: M master_bookmark
  > EOF
  A=* (glob)
  B=* (glob)
  C=* (glob)
  D=* (glob)
  E=* (glob)
  M=* (glob)
  $ mononoke_admin derived-data -R repo derive -T hg_augmented_manifests -i $M
  $ M_HG=$(mononoke_admin convert --from bonsai --to hg -R repo $M --derive)
  $ mononoke_admin cas-store --repo-name repo upload --full -i $M
  * Upload completed. * (glob)
  $ start_and_wait_for_mononoke_server

A client that fetches file content from CAS. Trees come from SLAPI with child
metadata, which the client keeps as aux data.
  $ sl clone -q mono:repo cas-client --noupdate
  $ cd cas-client
  $ sl config --local scmstore.cas-mode=files cas.sl-mode=native cas.use-case=source-control-testing edenapi.augmented-trees=true
  updated config in $TESTTMP/cas-client/.sl/config
  $ sl pull -q -r $M_HG

The CAS hit and the subsequent cache read both preserve the full content.
Without the escape block, the client would strip "\x01\nnot a header\n\x01\n"
as metadata:
  $ SL_LOG=cas_client=debug sl cat -r $M_HG f 2> $TESTTMP/log | od -c
  0000000 001  \n   n   o   t       a       h   e   a   d   e   r  \n 001
  0000020  \n   r   e   a   l       d   a   t   a  \n
  0000033
  $ grep -o 'CAS file fetch completed keys=[0-9]* hits=[0-9]*' $TESTTMP/log
  CAS file fetch completed keys=1 hits=1
  $ sl cat -r $M_HG f | od -c
  0000000 001  \n   n   o   t       a       h   e   a   d   e   r  \n 001
  0000020  \n   r   e   a   l       d   a   t   a  \n
  0000033

A client without CAS, with its own cache, gets the hg blob from SLAPI as
Mononoke stores it, and reads the full content:
  $ cd $TESTTMP
  $ sl clone -q mono:repo slapi-client --noupdate
  $ cd slapi-client
  $ sl config --local remotefilelog.cachepath=$TESTTMP/slapi-cache edenapi.augmented-trees=true
  updated config in $TESTTMP/slapi-client/.sl/config
  $ sl pull -q -r $M_HG
  $ sl cat -r $M_HG f | od -c
  0000000 001  \n   n   o   t       a       h   e   a   d   e   r  \n 001
  0000020  \n   r   e   a   l       d   a   t   a  \n
  0000033
