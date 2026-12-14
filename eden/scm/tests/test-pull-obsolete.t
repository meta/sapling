#require no-eden

  $ enable amend

  $ newserver server
  $ cd $TESTTMP/server
  $ echo base > base
  $ sl commit -Aqm base
  $ sl bookmark master

One client makes a commit, syncs, then amends it and syncs again.

  $ cd $TESTTMP
  $ clone server client1
  $ cd client1
  $ sl up -q remote/master
  $ echo a > a
  $ sl commit -Aqm first
  $ OLD=$(sl log -r . -T '{node}')
  $ sl cloud sync -q
  $ sl amend -qm "first (amended)"
  $ NEW=$(sl log -r . -T '{node}')
  $ sl cloud sync -q

Another client syncs only the newer version.

  $ cd $TESTTMP
  $ clone server client2
  $ cd client2
  $ sl cloud sync -q
  $ sl log -r 'draft()' -T '{desc}\n'
  first (amended)

Pulling the old version by hash leaves it hidden, so syncing does not bring it
back to the workspace.

  $ sl pull -r $OLD
  pulling from test:server
  searching for changes
  left old versions of commits hidden, as their newer versions are visible:
  - * -> * (amend) (glob)
  (use the newer versions, or run 'sl unhide *' to show the old ones) (glob)
  $ sl log -r 'draft()' -T '{desc}\n'
  first (amended)
  $ sl log -r $OLD -T '{desc}\n'
  first
  $ sl cloud sync -q
  $ cd $TESTTMP/client1
  $ sl cloud sync -q
  $ sl log -r 'draft()' -T '{desc}\n'
  first (amended)

Unhiding it on purpose shows it.

  $ cd $TESTTMP/client2
  $ sl unhide $OLD
  $ sl log -r 'draft()' -T '{desc}\n'
  first (amended)
  first

Pulling an old version that is already here but hidden leaves it hidden too.

  $ sl hide -q $OLD
  $ sl pull -r $OLD
  pulling from test:server
  left old versions of commits hidden, as their newer versions are visible:
  - * -> * (amend) (glob)
  (use the newer versions, or run 'sl unhide *' to show the old ones) (glob)
  $ sl log -r 'draft()' -T '{desc}\n'
  first (amended)

With pull.hide-obsolete=false, pulling shows it, as before.

  $ sl pull -r $OLD --config pull.hide-obsolete=false
  pulling from test:server
  $ sl log -r 'draft()' -T '{desc}\n'
  first (amended)
  first
  $ sl hide -q $OLD

An agent that checks out the old version on a new client is stopped: the pull
that fetches it leaves it hidden, so the guard on checking out old versions
applies.

  $ cd $TESTTMP
  $ clone server client3
  $ cd client3
  $ sl cloud sync -q
  $ CODING_AGENT_METADATA=id=test_agent sl goto $OLD
  pulling '*' from 'test:server' (glob)
  abort: checking out an old version of a commit risks diverging your stack:
  - * -> * (amend) (glob)
  (check out the newer version listed above instead, or run 'sl unhide *' to explicitly allow checking out this old commit) (glob)
  [255]

Pulling the old version together with the newer one, when neither is visible,
leaves the old one hidden: the newer version is made visible first.

  $ cd $TESTTMP
  $ clone server client4
  $ cd client4
  $ sl hide -q $NEW
  $ sl log -r 'draft()' -T '{desc}\n'
  $ sl pull -r $OLD -r $NEW
  pulling from test:server
  searching for changes
  left old versions of commits hidden, as their newer versions are visible:
  - * -> * (amend) (glob)
  (use the newer versions, or run 'sl unhide *' to show the old ones) (glob)
  $ sl log -r 'draft()' -T '{desc}\n'
  first (amended)

A commit whose newer version has landed is shown, as checking it out is allowed.

  $ cd $TESTTMP/client2
  $ sl debugmakepublic 'desc("first (amended)")'
  $ sl pull -r $OLD
  pulling from test:server
  $ sl log -r $OLD -T '{desc} {phase}\n'
  first draft
  $ sl log -r 'draft()' -T '{desc}\n'
  first

Pulling the old version together with a child of the newer one leaves the old
one hidden too: the child brings the newer version with it.

  $ cd $TESTTMP/client1
  $ echo b > b
  $ sl commit -Aqm second
  $ CHILD=$(sl log -r . -T '{node}')
  $ sl cloud sync -q
  $ cd $TESTTMP
  $ clone server client5
  $ cd client5
  $ sl hide -q $NEW
  $ sl log -r 'draft()' -T '{desc}\n'
  $ sl pull -r $OLD -r $CHILD
  pulling from test:server
  searching for changes
  left old versions of commits hidden, as their newer versions are visible:
  - * -> * (amend) (glob)
  (use the newer versions, or run 'sl unhide *' to show the old ones) (glob)
  $ sl log -r 'draft()' -T '{desc}\n'
  first (amended)
  second
