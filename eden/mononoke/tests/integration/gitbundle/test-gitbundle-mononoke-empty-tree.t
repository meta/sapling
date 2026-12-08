# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible
#require git

  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo repo --git
  created repo repo (id 1)
  $ BUNDLE_PATH="${TESTTMP}/repo_bundle.bundle"

Setup repository starting with empty tree and ending with empty tree
  $ testtool_drawdag -R repo --derive-all --no-default-files <<EOF
  > A-B-C
  > # bookmark: C heads/main
  > # modify: B plain_file something
  > # delete: C plain_file
  > EOF
  A=1b67a29aa79a804c85c94f1bef677daddf199deca00394423b2e8efef5efe6a8
  B=07b7edeeab956a1151c20254f1b09add84640afe8a4ca58d5134cbd20a459db5
  C=d670a93c7d77e055ce95f568fcf4cbf6176af1b290762c61aa76ee3f34c74ed0

Generate a Git bundle out of the Mononoke repo
  $ admin git-bundle create from-repo -R repo --output-location "$BUNDLE_PATH"

Test bundled repo verification
  $ git init -q empty_repo
  $ cd empty_repo
  $ git bundle verify -q $BUNDLE_PATH
  $TESTTMP/repo_bundle.bundle is okay
  $ cd ..

Test cloning the bundled repo
  $ git clone --mirror $BUNDLE_PATH cloned_git_repo
  Cloning into bare repository 'cloned_git_repo'...
  $ git -C cloned_git_repo log --format=%s main
  C
  B
  A

Test batched derivation
  $ admin derived-data -R "repo" derive --all-types -i "$C"
