# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible

setup configuration
  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo repo --hg
  created repo repo (id 1)

  $ testtool_drawdag -R repo --derive-all << 'EOF'
  > A
  > # modify: A "dir/subdir/file1" "content1"
  > # modify: A "dir/subdir/file2" "content2"
  > # modify: A "dir/subdir/nested/file3" "content3"
  > # modify: A "dir/other_file" "other"
  > # modify: A "root_file" "root"
  > # bookmark: A main
  > EOF
  A=2e0f51475f950f2c56963811a603dfeb832ab7d4c5c15cb0e05738a89a417126

Test 1: Basic directory deletion
  $ admin commit -R repo delete-directory --parent $A --path dir/subdir | tee $TESTTMP/delete_output
  Deleting 3 files under 'dir/subdir'
  * (glob)

  $ DELETE_CS_ID=$(tail -1 $TESTTMP/delete_output)

Verify the deletion commit
  $ admin fetch -R repo -i "$DELETE_CS_ID"
  BonsaiChangesetId: * (glob)
  Author: svcscm
  Message: Deleted via mononoke_admin commit delete-directory
  FileChanges:
  	 REMOVED: dir/subdir/file1
  	 REMOVED: dir/subdir/file2
  	 REMOVED: dir/subdir/nested/file3
  

Test 2: Error case - non-existent path
  $ admin commit -R repo delete-directory --parent $A --path nonexistent
  Error: Path 'nonexistent' does not exist in the given commit
  [1]

Test 3: Error case - path is a file, not a directory
  $ admin commit -R repo delete-directory --parent $A --path root_file
  Error: Path 'root_file' is a file, not a directory
  [1]
