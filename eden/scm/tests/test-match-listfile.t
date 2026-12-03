
#require no-eden


  $ configure modern

  $ newrepo

Empty listfile should not match everything.
  $ touch foo
  $ touch $TESTTMP/empty_listfile
  $ sl add listfile:$TESTTMP/empty_listfile
  *empty listfile $TESTTMP/empty_listfile matches nothing (glob)
  $ sl status
  ? foo

A list file that cannot be read is named in the error.
  >>> import os
  >>> _ = open(os.path.join(os.environ["TESTTMP"], "bad_listfile"), "wb").write(b"\xff\n")
  $ sl status listfile:$TESTTMP/bad_listfile
  abort: cannot read listfile:$TESTTMP/bad_listfile: stream did not contain valid UTF-8
  [255]

A blank line, or the NUL that ends a NUL-separated list, names no file.
  $ touch bar
  $ printf 'foo\n\n' > $TESTTMP/blank_listfile
  $ sl status listfile:$TESTTMP/blank_listfile
  ? foo
  $ printf 'foo\0' > $TESTTMP/nul_listfile
  $ sl status listfile0:$TESTTMP/nul_listfile
  ? foo
