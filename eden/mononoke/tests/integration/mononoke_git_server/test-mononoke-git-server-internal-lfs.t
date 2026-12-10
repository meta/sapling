# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible
#require git jq

# Without an upstream LFS server, the git server resolves LFS pointers by
# looking the object up in the Mononoke filestore (by its SHA256 alias)
# instead of fetching it over HTTP:
#   * the git-lfs pre-push hook uploads the object to the Mononoke LFS server,
#     which writes it to the repo's blobstore, then
#   * `git push` sends the commit (containing the pointer) to the git server,
#     which finds the object in the same blobstore.

  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo repo --git
  created repo repo (id 1)
  $ monolode config set -R repo repo_config.git_configs.git_lfs_interpret_pointers=true
  set repo_config.git_configs.git_lfs_interpret_pointers in the RepoSpec for repo
  $ testtool_drawdag -R repo --derive-all <<'EOF'
  > A-B-C
  > # bookmark: C heads/main
  > EOF
  A=aa53d24251ff3f54b1b2c29ae02826701b2abeb0079f1bb13b8434b54cd87675
  B=f8c75e41a0c4d29281df765f39de47bca1dcadfdc55ada4ccc2f6df567201658
  C=e32a1e342cdb1e38e88466b4c1a01ae9f410024017aa21dc0a1c5da6b3963bf2
  $ monolode start lfs
  lfs server is up at * (pid *) (glob)

# The LFS server hands out URLs for the address it listens on
  $ LFS_URL="http://localhost:$(monolode port lfs)/repo"
  $ monolode start git
  git server is up at * (pid *) (glob)

# Clone with LFS enabled, uploading to the LFS server above
  $ git lfs install >/dev/null
  $ monolode clone repo repo -- --config "lfs.url=$LFS_URL" 2>/dev/null
  $ cd repo
  $ echo "contents of LFS file resolved via internal filestore" > large_file
  $ git lfs track large_file
  Tracking "large_file"
  $ git add .gitattributes large_file
  $ git commit -aqm "new LFS change"
  $ git push -q 2>/dev/null
  Uploading LFS objects: 100% (1/1), 53 B | * B/s, done. (glob) (?)

# The bonsai records large_file as an LFS pointer, with the content resolved
# from the filestore
  $ admin fetch -R repo -B heads/main --json > fetched.json
  $ jq '.file_changes.large_file.Change.inner | {file_type, size, git_lfs}' fetched.json
  {
    "file_type": "Regular",
    "size": 53,
    "git_lfs": {
      "GitLfsPointer": {
        "non_canonical_pointer": null
      }
    }
  }
  $ CONTENT_ID=$(jq -r '.file_changes.large_file.Change.inner.content_id' fetched.json)
  $ admin filestore -R repo fetch --content-id "$CONTENT_ID"
  contents of LFS file resolved via internal filestore

# The LFS server saw only the client's upload: a batch call and the upload.
# Had the git server taken the HTTP path, downloads would show here too.
  $ monolode logs lfs | grep -E '^OUT < [A-Z]+ /repo/(objects|upload|download)'
  OUT < POST /repo/objects/batch 200 OK
  OUT < PUT /repo/upload/79f9e0f42c2fb07686f85ace2668024f867f8b65d04c572bd0f1b4a39c56cb4a/53?server_hostname=* 200 OK (glob)

# A clone without smudging keeps the pointer, whose sha256 is the filestore's
  $ cd "$TESTTMP"
  $ GIT_LFS_SKIP_SMUDGE=1 monolode clone repo repo2 -- --config "lfs.url=$LFS_URL" 2>/dev/null
  $ cd repo2
  $ cat large_file
  version https://git-lfs.github.com/spec/v1
  oid sha256:79f9e0f42c2fb07686f85ace2668024f867f8b65d04c572bd0f1b4a39c56cb4a
  size 53
  $ admin filestore -R repo metadata --content-id "$CONTENT_ID" | grep sha256
          sha256: Sha256(79f9e0f42c2fb07686f85ace2668024f867f8b65d04c572bd0f1b4a39c56cb4a),

# `git lfs pull` downloads the content from the LFS server
  $ git lfs pull 2>/dev/null
  $ cat large_file
  contents of LFS file resolved via internal filestore
