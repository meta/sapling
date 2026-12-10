# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible
#require git jq

# Verify the `x-git-allow-dangling-lfs-pointers` pushvar: when set, a `git
# push` whose LFS pointer can't be resolved (no matching SHA256 in the
# Mononoke filestore, which the git server reads LFS objects from) still
# succeeds. The pointer text itself becomes the file content and the file is
# stored as `GitLfs::FullContent` in the bonsai. Without the pushvar, the same
# push fails.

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
  $ monolode start git
  git server is up at * (pid *) (glob)
  $ monolode clone repo repo 2>/dev/null

# Disable git-lfs on the client so we can craft a raw LFS pointer file by
# hand and `git push` does NOT try to upload its content anywhere first.
  $ cd repo
  $ git lfs uninstall --local --skip-repo >/dev/null
  $ git config lfs.allowincompletepush true
  $ cat > .gitattributes <<'EOF'
  > dangling_file filter=lfs diff=lfs merge=lfs -text
  > EOF
  $ cat > dangling_file <<'EOF'
  > version https://git-lfs.github.com/spec/v1
  > oid sha256:baaaaaaddddd0000000000000000000000000000000000000000000000000000
  > size 1234
  > EOF
  $ git add .gitattributes dangling_file
  $ git commit -aqm "add dangling LFS pointer"

# Push without the pushvar. The git server finds nothing under
# sha256:baaaaaad.... This is a client error (the object was never uploaded),
# so the push is rejected with an actionable message rather than an HTTP 500.
  $ git push 2>&1 | grep -E "HTTP 500|fatal:|remote unpack failed"
  error: remote unpack failed: LFS files missing in Git LFS server. Please upload before pushing. Error:

# Push again with `x-git-allow-dangling-lfs-pointers: 1`. The pointer is
# still unresolvable, but the pushvar tells the git server to accept the
# pointer text itself as the file content. The push succeeds.
  $ git -c http.extraHeader="x-git-allow-dangling-lfs-pointers: 1" push
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
     *..*  main -> main (glob)

# The bonsai stores `dangling_file` as a regular file (`GitLfs::FullContent`),
# not a `GitLfsPointer`, holding the pointer text.
  $ admin fetch -R repo -B heads/main --json > fetched.json
  $ jq '.file_changes.dangling_file.Change.inner | {file_type, size, git_lfs}' fetched.json
  {
    "file_type": "Regular",
    "size": 129,
    "git_lfs": "FullContent"
  }
  $ admin filestore -R repo fetch --content-id "$(jq -r '.file_changes.dangling_file.Change.inner.content_id' fetched.json)"
  version https://git-lfs.github.com/spec/v1
  oid sha256:baaaaaaddddd0000000000000000000000000000000000000000000000000000
  size 1234
