# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#require jq
#debugruntest-compatible
#require git

  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo repo --git
  created repo repo (id 1)
  $ cat > limit_filesize.json <<'EOF'
  > {
  >   "limits": [
  >     {
  >       "path_regex": ".*",
  >       "max_bytes": 10
  >     }
  >   ]
  > }
  > EOF
  $ monolode config set -R repo repo_config.git_configs.git_lfs_interpret_pointers=true \
  >   'repo_config.hook_definitions={
  >     "limit_filesize": {
  >       "options_json": '"$(jq tojson limit_filesize.json)"',
  >       "bypasses": [{"pushvar": "ALLOW_LARGE_FILES=true"}]
  >     }
  >   }' \
  >   'repo_config.bookmark_rules={"all": {"includes": [{"regex": ".*"}], "hooks": {"limit_filesize": true}}}'
  set repo_config.git_configs.git_lfs_interpret_pointers in the RepoSpec for repo
  set repo_config.hook_definitions in the RepoSpec for repo
  set repo_config.bookmark_rules in the RepoSpec for repo
  $ testtool_drawdag -R repo --derive-all << EOF
  > A-B-C
  > # bookmark: C heads/main
  > # modify: C large_file regular lfs "contents of LFS file"
  > # modify: C .gitattributes "large_file filter=lfs diff=lfs merge=lfs -text\n"
  > EOF
  A=aa53d24251ff3f54b1b2c29ae02826701b2abeb0079f1bb13b8434b54cd87675
  B=f8c75e41a0c4d29281df765f39de47bca1dcadfdc55ada4ccc2f6df567201658
  C=b24b4b65219123f9552072ebcd3b38244aa74b0a78236994c260a598975831bc
  $ monolode start lfs git
  lfs server is up at * (pid *) (glob)
  git server is up at * (pid *) (glob)

  $ git lfs install > /dev/null
  $ monolode clone repo repo -- --config "lfs.url=http://localhost:$(monolode port lfs)/repo" 2>/dev/null
  $ cd repo

Try to push a change to non-LFS file
  $ echo contents of LFS file with some extra > some_new_large_file
  $ git add some_new_large_file
  $ git commit -aqm "non-lfs change"
  $ git push -q
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   ! [remote rejected] main -> main (hooks failed:
    limit_filesize for 06fdd952d6868be8bbeb3de09c472ef197152968: File size limit is 10 bytes. You tried to push file some_new_large_file that is over the limit (37 bytes, 3.70x the limit). This limit is enforced for files matching the following regex: ".*".
  
  WHY THIS IS BLOCKED: Large files have ongoing infrastructure costs — they impact caching systems, Mononoke, biggrep indexing, and permanent backups used by 30,000+ engineers.
  
  ALTERNATIVES TO CONSIDER:
  - Manifold: Store large binaries in blob storage
  - Dotslash: Distribute large tools without checking them in
  - Buckify: Package binaries as Buck-managed dependencies
  - LFS: Use Git LFS for large files that must be versioned
  - Split files: Break large files into smaller pieces
  
  IF ALTERNATIVES DO NOT WORK:
  1. Add @allow-large-files to your commit message (using `sl amend -e`).
  2. Request bypass approval at https://fburl.com/support/sourcecontrol.
  
  See https://fburl.com/landing_big_diffs for more details.
  
  For more information about hooks and bypassing, refer https://fburl.com/wiki/mb4wtk1j)
  error: failed to push some refs to 'https://localhost:$LOCAL_PORT/repos/git/ro/repo.git'
  [1]
  $ git reset --hard origin/main
  HEAD is now at 5d3e266 C

Push a change to LFS file (this should bypass the limit filesize hook)
  $ echo contents of LFS file with some extra > large_file
  $ git commit -aqm "new LFS change"
  $ git push -q
  Uploading LFS objects: 100% (1/1), 37 B | * done. (glob) (?)
  $ admin fetch -R repo -B heads/main
  BonsaiChangesetId: fc5704f49997cbc853714f0d5f506ec8256b3e4cbca9692c6aef46412b87e672
  Author: mononoke <mononoke@mononoke>
  Message: new LFS change
  
  FileChanges:
  	 ADDED/MODIFIED (LFS): large_file 408fae710285e464a70ce854d2bdb3d11cba5c9b8d48b135c212c7760681ec31
  
