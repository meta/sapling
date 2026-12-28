#require fsmonitor no-eden

  $ newclientrepo repo
  $ echo >> file1
  $ echo >> file2
  $ echo >> file3
  $ sl commit -Aqm base
  $ setconfig fsmonitor.watchman-changed-file-threshold=3
  $ sl status

# Editing a new file causes a treestate flush.
  $ echo >> file1

Defeat same-second behavior difference
  $ sleep 1

  $ SL_LOG=treestate::dirstate=debug sl status
  DEBUG treestate::dirstate: flushing dirty treestate
  M file1

# A second status does not cause a treestate flush.
  $ SL_LOG=treestate::dirstate=debug sl status
  DEBUG treestate::dirstate: skipping treestate flush - it is not dirty
  M file1

# Editing an already edited file does not cause a treestate flush.
  $ echo >> file1
  $ SL_LOG=treestate::dirstate=debug sl status
  DEBUG treestate::dirstate: skipping treestate flush - it is not dirty
  M file1

# Reverting a file to clean does cause a treestate flush.
  $ echo > file1
  $ SL_LOG=workingcopy::filesystem::watchmanfs::treestate=debug sl status 2>&1 | grep flushing || true

# Setup 3 edits for the next test
  $ echo >> file1
  $ echo >> file2
  $ echo >> file3
  $ SL_LOG=treestate::dirstate=debug sl status
  DEBUG treestate::dirstate: flushing dirty treestate
  M file1
  M file2
  M file3

# Editing less than watchman-changed-file-threshold files does not cause a
# treestate flush.
  $ echo >> file1
  $ echo >> file2
  $ SL_LOG=treestate::dirstate=debug sl status
  DEBUG treestate::dirstate: skipping treestate flush - it is not dirty
  M file1
  M file2
  M file3

# Editing more than watchman-changed-file-threshold files causes a dirstate
# flush because the clock is updated, even if the files were already considered
# edited.
  $ echo >> file3
  $ SL_LOG=treestate::dirstate=debug sl status
  DEBUG treestate::dirstate: flushing dirty treestate
  M file1
  M file2
  M file3
