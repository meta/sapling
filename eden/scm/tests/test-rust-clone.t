#require git no-eden

test rust clone

  $ eagerepo
  $ setconfig clone.use-rust=True
  $ setconfig remotefilelog.reponame=test-repo
  $ export LOG=cmdclone


 Prepare Source:

  $ newrepo e1
  $ drawdag << 'EOS'
  > E  # bookmark master = E
  > |
  > D
  > |
  > C  # bookmark stable = C
  > |
  > B
  > |
  > A
  > EOS

Test that nonsupported options fallback to python:

  $ cd $TESTTMP
  $ git init -q git-source
  $ sl clone --git "$TESTTMP/git-source" $TESTTMP/git-clone

Test rust clone
  $ sl clone -Uq test:e1 $TESTTMP/rust-clone --config remotenames.selectivepulldefault='master, stable'
  TRACE cmdclone: performing rust clone
   INFO clone_metadata{repo="test-repo"}: cmdclone: enter
  TRACE clone_metadata{repo="test-repo"}: cmdclone: fetching lazy commit data and bookmarks
   INFO clone_metadata{repo="test-repo"}: cmdclone: exit
   INFO get_update_target: cmdclone: enter
   INFO get_update_target: cmdclone: return=None
   INFO get_update_target: cmdclone: exit
  $ cd $TESTTMP/rust-clone

Check metalog is written and keys are tracked correctly
  $ sl dbsh -c 'ui.write(str(ml.get("remotenames")))'
  b'9bc730a19041f9ec7cb33c626e811aa233efb18c bookmarks remote/master\n26805aba1e600a82e93661149f2313866a221a7b bookmarks remote/stable\n' (no-eol)

Check configuration
  $ sl paths
  default = test:e1
  $ sl config remotefilelog.reponame
  test-repo

Check commits
  $ sl log -r tip -T "{desc}\n"
  E
  $ sl log -T "{desc}\n"
  E
  D
  C
  B
  A

Check basic operations
  $ sl up master
  5 files updated, 0 files merged, 0 files removed, 0 files unresolved
  $ echo newfile > newfile
  $ sl commit -Aqm 'new commit'

Test cloning with default destination
  $ cd $TESTTMP
  $ sl clone -Uq test:e1
  TRACE cmdclone: performing rust clone
   INFO clone_metadata{repo="test-repo"}: cmdclone: enter
  TRACE clone_metadata{repo="test-repo"}: cmdclone: fetching lazy commit data and bookmarks
   INFO clone_metadata{repo="test-repo"}: cmdclone: exit
   INFO get_update_target: cmdclone: enter
   INFO get_update_target: cmdclone: return=None
   INFO get_update_target: cmdclone: exit
  $ cd test-repo
  $ sl log -r tip -T "{desc}\n"
  E

Test cloning failures

  $ cd $TESTTMP
  $ FAILPOINTS=run::clone=return sl clone -Uq test:e1 $TESTTMP/failure-clone
  TRACE cmdclone: performing rust clone
   INFO clone_metadata{repo="test-repo"}: cmdclone: enter
  TRACE clone_metadata{repo="test-repo"}: cmdclone: fetching lazy commit data and bookmarks
  ERROR clone_metadata{repo="test-repo"}: cmdclone: error=Injected clone failure
   INFO clone_metadata{repo="test-repo"}: cmdclone: exit
  abort: Injected clone failure
  [255]
  $ [ -d $TESTTMP/failure-clone ]
  [1]

Check that preexisting directory is not removed in failure case
  $ mkdir failure-clone
  $ FAILPOINTS=run::clone=return sl clone -Uq test:e1 $TESTTMP/failure-clone
  TRACE cmdclone: performing rust clone
   INFO clone_metadata{repo="test-repo"}: cmdclone: enter
  TRACE clone_metadata{repo="test-repo"}: cmdclone: fetching lazy commit data and bookmarks
  ERROR clone_metadata{repo="test-repo"}: cmdclone: error=Injected clone failure
   INFO clone_metadata{repo="test-repo"}: cmdclone: exit
  abort: Injected clone failure
  [255]
  $ [ -d $TESTTMP/failure-clone ]
  $ [ -d $TESTTMP/failure-clone/.sl ]
  [1]

Check that prexisting repo is not modified
  $ mkdir $TESTTMP/failure-clone/.sl
  $ touch $TESTTMP/failure-clone/.sl/requires
  $ sl clone -Uq test:e1 $TESTTMP/failure-clone
  TRACE cmdclone: performing rust clone
  abort: .sl directory already exists at clone destination $TESTTMP/failure-clone
  [255]
  $ [ -d $TESTTMP/failure-clone/.sl ]

Test default-destination-dir
  $ sl clone -Uq test:e1 --config clone.default-destination-dir="$TESTTMP/manually-set-dir"
  TRACE cmdclone: performing rust clone
   INFO clone_metadata{repo="test-repo"}: cmdclone: enter
  TRACE clone_metadata{repo="test-repo"}: cmdclone: fetching lazy commit data and bookmarks
   INFO clone_metadata{repo="test-repo"}: cmdclone: exit
   INFO get_update_target: cmdclone: enter
   INFO get_update_target: cmdclone: return=None
   INFO get_update_target: cmdclone: exit
  $ ls $TESTTMP | grep manually-set-dir
  manually-set-dir

Test that we get an error when not specifying a destination directory and running in plain mode
  $ HGPLAIN=1 sl clone -Uq test:e1
  abort: DEST must be specified because HGPLAIN is enabled
  [255]
  $ HGPLAINEXCEPT=default_clone_dir sl clone -Uq test:e1 --config remotefilelog.reponame=test-repo-notquite
  TRACE cmdclone: performing rust clone
   INFO clone_metadata{repo="test-repo-notquite"}: cmdclone: enter
  TRACE clone_metadata{repo="test-repo-notquite"}: cmdclone: fetching lazy commit data and bookmarks
   INFO clone_metadata{repo="test-repo-notquite"}: cmdclone: exit
   INFO get_update_target: cmdclone: enter
   INFO get_update_target: cmdclone: return=None
   INFO get_update_target: cmdclone: exit

Not an error for bookmarks to not exist
  $ sl clone -Uq test:e1 $TESTTMP/no-bookmarks --config remotenames.selectivepulldefault=banana
  TRACE cmdclone: performing rust clone
   INFO clone_metadata{repo="test-repo"}: cmdclone: enter
  TRACE clone_metadata{repo="test-repo"}: cmdclone: fetching lazy commit data and bookmarks
   INFO clone_metadata{repo="test-repo"}: cmdclone: exit
   INFO get_update_target: cmdclone: enter
   INFO get_update_target: cmdclone: return=None
   INFO get_update_target: cmdclone: exit
remotenames.selectivepulldefault gets persisted
  $ sl -R $TESTTMP/no-bookmarks config remotenames.selectivepulldefault
  banana

Can specify selectivepull branch via URL fragment:
  $ sl clone -Uq test:e1#banana $TESTTMP/fragment
  TRACE cmdclone: performing rust clone
   INFO clone_metadata{repo="test-repo"}: cmdclone: enter
  TRACE clone_metadata{repo="test-repo"}: cmdclone: fetching lazy commit data and bookmarks
   INFO clone_metadata{repo="test-repo"}: cmdclone: exit
   INFO get_update_target: cmdclone: enter
   INFO get_update_target: cmdclone: return=None
   INFO get_update_target: cmdclone: exit
  $ sl -R $TESTTMP/fragment config remotenames.selectivepulldefault
  banana
  $ sl -R $TESTTMP/fragment paths
  default = test:e1

Test various --eden errors:
  $ sl clone -Uq test:e1 --eden-backing-repo /foo/bar
  abort: --eden-backing-repo requires --eden
  [255]
  $ sl clone -q test:e1 -u foo --eden
  abort: some specified options are not compatible with --eden
  [255]
  $ sl clone -Uq test:e1 --eden
  abort: --noupdate is not compatible with --eden
  [255]
  $ sl clone -q test:e1 --eden --config clone.use-rust=0
  abort: --eden requires --config clone.use-rust=True
  [255]

Refuse a mononoke:// URL that puts the repo name where the server goes, even with a
configured repo name, or with -u (Python clone). The hint only suggests a scheme
that reaches the repo:
  $ sl clone --config 'schemes.mono=mononoke://{1}' mononoke://fbsource repo-as-server
  abort: mononoke://fbsource names a server called 'fbsource', not a repo
  (mononoke:// URLs have the form mononoke://SERVER/REPO; to clone the repo 'fbsource', use mononoke://SERVER/fbsource)
  [255]
  $ sl clone -u foo --config 'schemes.fb=mononoke://example.com/{1}' mononoke://fbsource/ repo-as-server
  abort: mononoke://fbsource/ names a server called 'fbsource', not a repo
  (mononoke:// URLs have the form mononoke://SERVER/REPO; to clone the repo 'fbsource', use fb:fbsource)
  [255]
  $ test -e repo-as-server
  [1]

Git clones reject --eden before attempting to connect or creating a destination:
  $ sl clone --git --eden "$TESTTMP/git-source" git-eden-explicit
  abort: --eden is not supported for git repos
  [255]
  $ sl clone --eden "git+file://$TESTTMP/git-source" git-eden-inferred
  abort: --eden is not supported for git repos
  [255]
  $ sl clone --eden https://example.invalid/repo git-eden-https
  abort: --eden is not supported for git repos
  [255]
  $ sl clone --eden git@example.invalid:repo git-eden-scp
  abort: --eden is not supported for git repos
  [255]
  $ [ -d git-eden-explicit ] || [ -d git-eden-inferred ] || [ -d git-eden-https ] || [ -d git-eden-scp ]
  [1]

Other Python fallback sources must not silently ignore --eden:
  $ sl clone --eden http://example.invalid/repo unsupported-eden-source
  abort: --eden is not supported for this source
  [255]

An explicit --no-eden still allows a Git clone:
  $ sl clone --no-eden "git+file://$TESTTMP/git-source" git-no-eden

Don't delete repo on error if --debug:
  $ FAILPOINTS=run::clone=return sl clone -Uq test:e1 $TESTTMP/debug-failure --debug 2>/dev/null
  [255]
  $ ls $TESTTMP/debug-failure

Can clone eagerepo without scheme:
  $ cd
  $ sl clone ./e1 no_scheme
  Cloning test-repo into $TESTTMP/no_scheme
  TRACE cmdclone: performing rust clone
   INFO clone_metadata{repo="test-repo"}: cmdclone: enter
  TRACE clone_metadata{repo="test-repo"}: cmdclone: fetching lazy commit data and bookmarks
   INFO clone_metadata{repo="test-repo"}: cmdclone: exit
   INFO get_update_target: cmdclone: enter
   INFO get_update_target: cmdclone: return=Some((HgId("9bc730a19041f9ec7cb33c626e811aa233efb18c"), "master"))
   INFO get_update_target: cmdclone: exit
  Checking out 'master'
  5 files updated
  $ grep remote no_scheme/.sl/requires
  remotefilelog
Make sure we wrote out the absolute path.
  $ sl -R no_scheme config paths.default
  $TESTTMP/e1

Can pick bookmark or commit using -u:
  $ sl clone -u $D test:e1 d_clone --config experimental.rust-clone-updaterev=true
  Cloning test-repo into $TESTTMP/d_clone
  TRACE cmdclone: performing rust clone
   INFO clone_metadata{repo="test-repo"}: cmdclone: enter
  TRACE clone_metadata{repo="test-repo"}: cmdclone: fetching lazy commit data and bookmarks
   INFO clone_metadata{repo="test-repo"}: cmdclone: exit
   INFO get_update_target: cmdclone: enter
   INFO get_update_target: cmdclone: return=Some((HgId("f585351a92f85104bff7c284233c338b10eb1df7"), "f585351a92f85104bff7c284233c338b10eb1df7"))
   INFO get_update_target: cmdclone: exit
  Checking out 'f585351a92f85104bff7c284233c338b10eb1df7'
  4 files updated
  $ sl whereami -R d_clone
  f585351a92f85104bff7c284233c338b10eb1df7

  $ sl clone -u stable test:e1 stable_clone --config remotenames.selectivepulldefault='master, stable' --config experimental.rust-clone-updaterev=true
  Cloning test-repo into $TESTTMP/stable_clone
  TRACE cmdclone: performing rust clone
   INFO clone_metadata{repo="test-repo"}: cmdclone: enter
  TRACE clone_metadata{repo="test-repo"}: cmdclone: fetching lazy commit data and bookmarks
   INFO clone_metadata{repo="test-repo"}: cmdclone: exit
   INFO get_update_target: cmdclone: enter
   INFO get_update_target: cmdclone: return=Some((HgId("26805aba1e600a82e93661149f2313866a221a7b"), "stable"))
   INFO get_update_target: cmdclone: exit
  Checking out 'stable'
  3 files updated
  $ sl whereami -R stable_clone
  26805aba1e600a82e93661149f2313866a221a7b


Don't perform any queries for null commit id.
  $ LOG= sl clone -Uq ./e1 no_workingcopy
  $ cd no_workingcopy
  $ LOG=dag::protocol=trace sl status -m 2>trace
  $ grep 0000000000000000000000000000000000000000 trace
  [1]


Can clone legacy repo using Rust clone
  $ newrepo legacy --config format.use-eager-repo=false
  $ drawdag <<EOS
  > A # bookmark master = A
  > EOS
  $ cd
  $ sl clone -q ssh://user@dummy/legacy legacy_client
  TRACE cmdclone: performing rust clone
   INFO clone_metadata{repo="test-repo"}: cmdclone: enter
  TRACE clone_metadata{repo="test-repo"}: cmdclone: fetching lazy commit data and bookmarks
   INFO clone_metadata{repo="test-repo"}: cmdclone: exit
   INFO get_update_target: cmdclone: enter
   INFO get_update_target: cmdclone: return=Some((HgId("426bada5c67598ca65036d57d9e4b64b0c1ce7a0"), "master"))
   INFO get_update_target: cmdclone: exit
