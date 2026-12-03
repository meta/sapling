/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#include "eden/fs/inodes/FSKitDispatcherImpl.h"

#include <algorithm>
#include <chrono>
#include <optional>
#include <string>
#include <string_view>
#include <thread>
#include <vector>

#include <folly/ScopeGuard.h>
#include <folly/io/IOBuf.h>
#include <folly/test/TestUtils.h>
#include <gtest/gtest.h>

#include "eden/common/utils/FaultInjector.h"
#include "eden/fs/fskit/FSKitDispatcher.h"
#include "eden/fs/inodes/EdenMount.h"
#include "eden/fs/inodes/FileInode.h"
#include "eden/fs/inodes/InodeMap.h"
#include "eden/fs/inodes/InodeMetadata.h"
#include "eden/fs/inodes/ServerState.h"
#include "eden/fs/inodes/TreeInode.h"
#include "eden/fs/store/ObjectFetchContext.h"
#include "eden/fs/testharness/FakeBackingStore.h"
#include "eden/fs/testharness/FakeTreeBuilder.h"
#include "eden/fs/testharness/TestMount.h"

using namespace std::chrono_literals;

namespace facebook::eden {

namespace {

constexpr std::chrono::seconds kWait{10};

class FSKitDispatcherTest : public ::testing::Test {
 protected:
  FSKitDispatcherTest() {
    mount_.setMountProtocol(MountProtocol::FSKIT);
    FakeTreeBuilder builder;
    builder.setFile("dir/committed.txt", "hello fskit\n");
    builder.setFile("restricted/secret.txt", "secret\n");
    builder.setDirIsRestricted("restricted");
    mount_.initialize(builder);
    dispatcher_ =
        std::make_unique<FSKitDispatcherImpl>(mount_.getEdenMount().get());
  }

  /** Drive an ImmediateFuture to completion under TestMount's executor. */
  template <typename T>
  T get(ImmediateFuture<T>&& future) {
    auto fut = std::move(future).semi().via(mount_.getServerExecutor().get());
    mount_.drainServerExecutor();
    return std::move(fut).get(kWait);
  }

  InodeNumber rootIno() {
    return mount_.getEdenMount()->getRootInode()->getNodeId();
  }

  TestMount mount_;
  std::unique_ptr<FSKitDispatcherImpl> dispatcher_;
  ObjectFetchContextPtr context_ = ObjectFetchContext::getNullContext();
};

/**
 * The offset that resumes after an entry: 1 after ".", 2 after "..", and the
 * entry's inode number plus 2 after any other entry.
 */
FileOffset offsetAfter(const FSKitDispatcher::ReaddirEntry& entry) {
  if (entry.name == ".") {
    return 1;
  }
  if (entry.name == "..") {
    return 2;
  }
  return static_cast<FileOffset>(entry.ino.get() + 2);
}

} // namespace

TEST_F(FSKitDispatcherTest, lookupGetattrReaddir) {
  auto [dirIno, dirStat, dirName] =
      get(dispatcher_->lookup(rootIno(), PathComponent{"dir"}, context_));
  EXPECT_TRUE(S_ISDIR(dirStat.st_mode));
  EXPECT_EQ("dir"_pc, dirName);

  auto [fileIno, fileStat, fileName] = get(
      dispatcher_->lookup(dirIno, PathComponent{"committed.txt"}, context_));
  EXPECT_TRUE(S_ISREG(fileStat.st_mode));
  EXPECT_EQ(12, fileStat.st_size);

  auto statAgain = get(dispatcher_->getattr(fileIno, context_));
  EXPECT_EQ(fileStat.st_size, statAgain.st_size);

  auto res = get(dispatcher_->read(fileIno, 4096, 0, context_));
  EXPECT_TRUE(res.isEof);
  EXPECT_EQ("hello fskit\n", res.data->moveToFbString().toStdString());

  auto page = get(dispatcher_->readdir(dirIno, 0, 100, context_));
  EXPECT_TRUE(page.isEof);
  // ".", "..", and the committed file.
  EXPECT_EQ(3, page.entries.size());
  EXPECT_EQ("committed.txt", page.entries.back().name);

  // Return the two lookup references.
  dispatcher_->reclaim(dirIno, 1);
  dispatcher_->reclaim(fileIno, 1);
}

TEST_F(FSKitDispatcherTest, readdirListsLargeDirectoryOnceForEachPageSize) {
  mount_.mkdir("big");
  std::vector<std::string> expected;
  for (int i = 0; i < 600; ++i) {
    expected.push_back("file-" + std::to_string(i));
    mount_.addFile("big/" + expected.back(), "");
  }
  std::sort(expected.begin(), expected.end());
  expected.insert(expected.begin(), {".", ".."});
  auto [dirIno, dirStat, dirName] =
      get(dispatcher_->lookup(rootIno(), PathComponent{"big"}, context_));

  for (uint32_t pageSize : {1u, 2u, 256u, 4096u}) {
    SCOPED_TRACE(pageSize);
    std::vector<std::string> names;
    FileOffset offset = 0;
    bool isEof = false;
    while (!isEof) {
      auto page = get(dispatcher_->readdir(dirIno, offset, pageSize, context_));
      ASSERT_FALSE(page.entries.empty());
      if (!page.isEof) {
        EXPECT_EQ(pageSize, page.entries.size());
      }
      for (const auto& entry : page.entries) {
        names.push_back(entry.name);
      }
      // A listing that repeats entries must not loop forever.
      ASSERT_LE(names.size(), expected.size());
      offset = offsetAfter(page.entries.back());
      isEof = page.isEof;
    }

    // The files are listed in inode-number order, after "." and "..".
    ASSERT_LE(2u, names.size());
    std::sort(names.begin() + 2, names.end());
    EXPECT_EQ(expected, names);
  }

  dispatcher_->reclaim(dirIno, 1);
}

TEST_F(FSKitDispatcherTest, readdirRechecksRestrictedDirectory) {
  mount_.updateEdenConfig({{"acl:restricted-tree-ttl-seconds", "0"}});
  auto restricted = mount_.getTreeInode("restricted");
  ASSERT_TRUE(restricted->isRestricted());
  auto ino = restricted->getNodeId();
  auto treeId = restricted->getObjectId().value();

  mount_.getBackingStore()->setCheckPermissionResult(treeId, false);
  try {
    get(dispatcher_->readdir(ino, 0, 100, context_));
    FAIL() << "expected EACCES";
  } catch (const std::system_error& error) {
    EXPECT_EQ(EACCES, error.code().value());
  }

  mount_.getBackingStore()->setCheckPermissionResult(treeId, true);
  auto page = get(dispatcher_->readdir(ino, 0, 100, context_));
  EXPECT_TRUE(page.isEof);
  // ".", ".." and the file.
  EXPECT_EQ(3, page.entries.size());
  EXPECT_EQ("secret.txt", page.entries.back().name);
}

TEST_F(FSKitDispatcherTest, readdirDoesNotWaitForRestrictedDirectoryRecheck) {
  mount_.updateEdenConfig({{"acl:restricted-tree-ttl-seconds", "0"}});
  auto restricted = mount_.getTreeInode("restricted");
  ASSERT_TRUE(restricted->isRestricted());
  auto treeId = restricted->getObjectId().value();
  mount_.getBackingStore()->setCheckPermissionResult(treeId, true);
  // The recheck passes and then fetches the directory's tree.
  auto* tree = mount_.getBackingStore()->getStoredTree(treeId);
  tree->notReady();

  // A debug build defers every ImmediateFuture continuation, so the request
  // is driven before it is expected to still be pending.
  auto listing = dispatcher_->readdir(restricted->getNodeId(), 0, 100, context_)
                     .semi()
                     .via(mount_.getServerExecutor().get());
  mount_.drainServerExecutor();
  EXPECT_FALSE(listing.isReady());

  tree->setReady();
  mount_.drainServerExecutor();
  auto page = std::move(listing).get(kWait);
  EXPECT_EQ("secret.txt", page.entries.back().name);
}

TEST_F(FSKitDispatcherTest, createWriteReadUnlink) {
  auto [ino, st] = get(
      dispatcher_->create(rootIno(), PathComponent{"new.txt"}, 0644, context_));
  EXPECT_TRUE(S_ISREG(st.st_mode));

  auto written = get(
      dispatcher_->write(ino, folly::IOBuf::copyBuffer("abc"), 0, context_));
  EXPECT_EQ(3, written);

  get(dispatcher_->fsync(ino, false, context_));
  get(dispatcher_->fsync(ino, true, context_));

  auto res = get(dispatcher_->read(ino, 4096, 0, context_));
  EXPECT_EQ("abc", res.data->moveToFbString().toStdString());

  DesiredMetadata truncate;
  truncate.size = 1;
  auto postStat = get(dispatcher_->setattr(ino, truncate, context_));
  EXPECT_EQ(1, postStat.st_size);

  get(dispatcher_->unlink(rootIno(), PathComponent{"new.txt"}, context_));
  EXPECT_THROW(
      get(dispatcher_->lookup(rootIno(), PathComponent{"new.txt"}, context_)),
      std::system_error);
  dispatcher_->reclaim(ino, 1);
}

TEST_F(FSKitDispatcherTest, symlinkReadlink) {
  auto [ino, st] = get(dispatcher_->symlink(
      rootIno(), PathComponent{"link"}, "dir/committed.txt", context_));
  EXPECT_TRUE(S_ISLNK(st.st_mode));
  EXPECT_EQ("dir/committed.txt", get(dispatcher_->readlink(ino, context_)));

  dispatcher_->reclaim(ino, 1);
}

TEST_F(FSKitDispatcherTest, mknodSocket) {
  auto [ino, st] = get(dispatcher_->mknod(
      rootIno(), PathComponent{"socket"}, S_IFSOCK | 0600, 0, context_));
  EXPECT_TRUE(S_ISSOCK(st.st_mode));
  EXPECT_EQ(0600, st.st_mode & 07777);

  dispatcher_->reclaim(ino, 1);
}

TEST_F(FSKitDispatcherTest, privilegeBitsFollowNfsDispatcher) {
  constexpr mode_t kPrivilegeBits = S_ISUID | S_ISGID | S_ISVTX;

  auto [ino, st] = get(dispatcher_->create(
      rootIno(), PathComponent{"new.txt"}, kPrivilegeBits | 0644, context_));
  EXPECT_EQ(0644, st.st_mode & 07777);

  DesiredMetadata chmod;
  chmod.mode = kPrivilegeBits | 0644;
  auto postStat = get(dispatcher_->setattr(ino, chmod, context_));
  EXPECT_EQ(kPrivilegeBits | 0644, postStat.st_mode & 07777);

  dispatcher_->reclaim(ino, 1);
}

TEST_F(FSKitDispatcherTest, mkdirRenameRmdir) {
  auto [dirIno, dirStat] =
      get(dispatcher_->mkdir(rootIno(), PathComponent{"d1"}, 0755, context_));
  EXPECT_TRUE(S_ISDIR(dirStat.st_mode));

  auto [fileIno, fileStat] =
      get(dispatcher_->create(dirIno, PathComponent{"a"}, 0644, context_));
  const auto renamed = get(dispatcher_->rename(
      dirIno, PathComponent{"a"}, dirIno, PathComponent{"b"}, context_));
  EXPECT_EQ(fileIno.get(), renamed.moved.st_ino);
  EXPECT_EQ(dirIno.get(), renamed.fromDir.st_ino);
  EXPECT_EQ(dirIno.get(), renamed.toDir.st_ino);
  auto [renamedIno, renamedStat, renamedName] =
      get(dispatcher_->lookup(dirIno, PathComponent{"b"}, context_));
  EXPECT_EQ(fileIno, renamedIno);

  get(dispatcher_->unlink(dirIno, PathComponent{"b"}, context_));
  get(dispatcher_->rmdir(rootIno(), PathComponent{"d1"}, context_));
  dispatcher_->reclaim(dirIno, 1);
  // create and the lookup each returned fileIno.
  dispatcher_->reclaim(fileIno, 2);
}

TEST_F(FSKitDispatcherTest, renameFailsBeforeRenamingWhenMovedItemStatFails) {
  auto [dirIno, dirStat, dirName] =
      get(dispatcher_->lookup(rootIno(), PathComponent{"dir"}, context_));
  // The file was never stat'd, so its inode does not hold its size and the
  // stat before the rename has to fetch it.
  mount_.getServerState()->getFaultInjector().injectError(
      "getBlobAuxData", ".*", std::system_error(EIO, std::generic_category()));

  try {
    get(dispatcher_->rename(
        dirIno,
        PathComponent{"committed.txt"},
        dirIno,
        PathComponent{"renamed.txt"},
        context_));
    FAIL() << "expected the stat of the moved item to fail";
  } catch (const std::system_error& error) {
    EXPECT_EQ(EIO, error.code().value());
  }
  EXPECT_EQ(
      (std::vector<PathComponent>{PathComponent{"committed.txt"}}),
      mount_.getTreeInode("dir")->getChildNames());

  dispatcher_->reclaim(dirIno, 1);
}

TEST_F(FSKitDispatcherTest, renameUnloadedDirsAndEntries) {
  mount_.mkdir("dst");
  mount_.addFile("dst/target.txt", "old");
  auto [dirIno, dirStat, dirName] =
      get(dispatcher_->lookup(rootIno(), PathComponent{"dir"}, context_));
  auto [dstIno, dstStat, dstName] =
      get(dispatcher_->lookup(rootIno(), PathComponent{"dst"}, context_));
  auto [fileIno, fileStat, fileName] = get(
      dispatcher_->lookup(dirIno, PathComponent{"committed.txt"}, context_));
  auto [targetIno, targetStat, targetName] =
      get(dispatcher_->lookup(dstIno, PathComponent{"target.txt"}, context_));

  // Unload both parent directories and both children so rename() has to reload
  // the parents, the moved file, and the replaced destination.
  mount_.getRootInode()->unloadChildrenNow();
  auto* inodeMap = mount_.getEdenMount()->getInodeMap();
  ASSERT_FALSE(inodeMap->lookupLoadedInode(dirIno));
  ASSERT_FALSE(inodeMap->lookupLoadedInode(dstIno));
  ASSERT_FALSE(inodeMap->lookupLoadedInode(fileIno));
  ASSERT_FALSE(inodeMap->lookupLoadedInode(targetIno));

  const auto renamed = get(dispatcher_->rename(
      dirIno,
      PathComponent{"committed.txt"},
      dstIno,
      PathComponent{"target.txt"},
      context_));
  EXPECT_EQ(fileIno.get(), renamed.moved.st_ino);
  EXPECT_EQ(12, renamed.moved.st_size);
  EXPECT_EQ(dirIno.get(), renamed.fromDir.st_ino);
  // Empty after the rename: only "." and "..".
  EXPECT_EQ(2, renamed.fromDir.st_nlink);
  EXPECT_EQ(dstIno.get(), renamed.toDir.st_ino);
  // "." and ".." plus the moved file replacing target.txt.
  EXPECT_EQ(3, renamed.toDir.st_nlink);
  EXPECT_EQ("hello fskit\n", mount_.readFile("dst/target.txt"));
  EXPECT_TRUE(mount_.getTreeInode("dir")->getChildNames().empty());

  dispatcher_->reclaim(dirIno, 1);
  dispatcher_->reclaim(dstIno, 1);
  dispatcher_->reclaim(fileIno, 1);
  dispatcher_->reclaim(targetIno, 1);
}

TEST_F(FSKitDispatcherTest, renameReturnsMovedAttributesFromAfterTheRename) {
  auto [dirIno, dirStat] =
      get(dispatcher_->mkdir(rootIno(), PathComponent{"d1"}, 0755, context_));
  auto [fileIno, fileStat] =
      get(dispatcher_->create(dirIno, PathComponent{"a"}, 0644, context_));
  auto [replacedIno, replacedStat] =
      get(dispatcher_->create(dirIno, PathComponent{"b"}, 0644, context_));

  // Stop the rename while it replaces "b", after its first stat of "a".
  auto& faults = mount_.getServerState()->getFaultInjector();
  faults.injectBlock("TreeInode::doRename", "b", /*count=*/1);
  std::optional<FSKitDispatcher::RenameRes> renamed;
  std::string failure;
  std::thread request{[&] {
    try {
      renamed = dispatcher_
                    ->rename(
                        dirIno,
                        PathComponent{"a"},
                        dirIno,
                        PathComponent{"b"},
                        context_)
                    .get(kWait);
    } catch (const std::exception& error) {
      failure = error.what();
    }
  }};
  SCOPE_EXIT {
    faults.removeFault("TreeInode::doRename", "b");
    faults.unblock("TreeInode::doRename", "b");
    if (request.joinable()) {
      request.join();
    }
  };

  ASSERT_TRUE(faults.waitUntilBlocked("TreeInode::doRename", kWait));
  // A write that completes while the rename is still running.
  get(dispatcher_->write(
      fileIno, folly::IOBuf::copyBuffer("abc"), 0, context_));
  faults.unblock("TreeInode::doRename", "b");
  request.join();

  ASSERT_EQ("", failure);
  ASSERT_TRUE(renamed.has_value());
  EXPECT_EQ(fileIno.get(), renamed->moved.st_ino);
  EXPECT_EQ(3, renamed->moved.st_size);

  dispatcher_->reclaim(dirIno, 1);
  dispatcher_->reclaim(fileIno, 1);
  dispatcher_->reclaim(replacedIno, 1);
}

TEST_F(FSKitDispatcherTest, renameMissingSourceFails) {
  try {
    get(dispatcher_->rename(
        rootIno(),
        PathComponent{"missing"},
        rootIno(),
        PathComponent{"other"},
        context_));
    FAIL() << "expected ENOENT";
  } catch (const std::system_error& error) {
    EXPECT_EQ(ENOENT, error.code().value());
  }
}

TEST_F(FSKitDispatcherTest, renameDirectoryIntoAnotherDirectory) {
  auto [srcDirIno, srcDirStat] =
      get(dispatcher_->mkdir(rootIno(), PathComponent{"src"}, 0755, context_));
  auto [nonEmptyIno, nonEmptyStat] = get(
      dispatcher_->mkdir(rootIno(), PathComponent{"nonempty"}, 0755, context_));
  auto [innerIno, innerStat] =
      get(dispatcher_->create(nonEmptyIno, PathComponent{"f"}, 0644, context_));

  // Valid directory rename succeeds and updates parent nlink.
  const auto renamed = get(dispatcher_->rename(
      rootIno(),
      PathComponent{"src"},
      nonEmptyIno,
      PathComponent{"moved_dir"},
      context_));
  EXPECT_EQ(srcDirIno.get(), renamed.moved.st_ino);
  EXPECT_TRUE(S_ISDIR(renamed.moved.st_mode));
  EXPECT_EQ(rootIno().get(), renamed.fromDir.st_ino);
  EXPECT_EQ(nonEmptyIno.get(), renamed.toDir.st_ino);
  // ".", "..", "f", and "moved_dir".
  EXPECT_EQ(4, renamed.toDir.st_nlink);

  get(dispatcher_->rmdir(nonEmptyIno, PathComponent{"moved_dir"}, context_));
  get(dispatcher_->unlink(nonEmptyIno, PathComponent{"f"}, context_));
  get(dispatcher_->rmdir(rootIno(), PathComponent{"nonempty"}, context_));
  dispatcher_->reclaim(srcDirIno, 1);
  dispatcher_->reclaim(nonEmptyIno, 1);
  dispatcher_->reclaim(innerIno, 1);
}

namespace {

constexpr std::string_view kContents = "contents\n";

struct FSKitDispatcherImplTest : ::testing::Test {
  FSKitDispatcherImplTest() {
    mount.setMountProtocol(MountProtocol::FSKIT);
    FakeTreeBuilder builder;
    builder.setFile("file.txt", kContents);
    mount.initialize(builder);
    dispatcher =
        std::make_unique<FSKitDispatcherImpl>(mount.getEdenMount().get());
  }

  InodeNumber lookupFile() {
    return dispatcher
        ->lookup(
            kRootNodeId,
            PathComponent{"file.txt"},
            ObjectFetchContext::getNullContext())
        .get(0ms)
        .ino;
  }

  // The extension's reference lifecycle that produces this call order: FSKit
  // reclaims item A for file.txt and the extension queues A's reclaim (it
  // batches reclaims for 1ms); meanwhile a fresh kernel lookup creates item B
  // for the same inode. The daemon sees lookup (A), lookup (B), reclaim(A),
  // and the extension still holds B.
  InodeNumber lookupTwiceThenReclaimOne() {
    auto ino = lookupFile();
    EXPECT_EQ(ino, lookupFile());
    dispatcher->reclaim(ino, 1);
    return ino;
  }

  TestMount mount;
  std::unique_ptr<FSKitDispatcherImpl> dispatcher;
};

} // namespace

TEST_F(FSKitDispatcherImplTest, lateReclaimOfReplacedItemKeepsNewReference) {
  auto ino = lookupTwiceThenReclaimOne();

  auto file = mount.getFileInode("file.txt"_relpath);
  EXPECT_EQ(1u, file->debugGetFsRefcount());

  dispatcher->reclaim(ino, 1);
  EXPECT_EQ(0u, file->debugGetFsRefcount());
}

TEST_F(FSKitDispatcherImplTest, unlinkedFileStaysReachableWhileReferenced) {
  auto ino = lookupTwiceThenReclaimOne();

  // The file is removed while the extension still holds item B, e.g. an open
  // file that a process keeps reading after rm.
  dispatcher
      ->unlink(
          kRootNodeId,
          PathComponent{"file.txt"},
          ObjectFetchContext::getNullContext())
      .get(0ms);

  const auto st =
      dispatcher->getattr(ino, ObjectFetchContext::getNullContext()).get(0ms);
  EXPECT_EQ(static_cast<off_t>(kContents.size()), st.st_size);

  // Reclaiming item B returns the last reference and EdenFS forgets the inode.
  dispatcher->reclaim(ino, 1);
  EXPECT_THROW_ERRNO(
      dispatcher->getattr(ino, ObjectFetchContext::getNullContext()).get(0ms),
      ESTALE);
}

TEST(FSKitDispatcherCaseTest, lookupReturnsTheStoredSpelling) {
  TestMount mount{CaseSensitivity::Insensitive};
  mount.setMountProtocol(MountProtocol::FSKIT);
  FakeTreeBuilder builder;
  builder.setFile("README", kContents);
  mount.initialize(builder);
  FSKitDispatcherImpl dispatcher{mount.getEdenMount().get()};

  const auto found = dispatcher
                         .lookup(
                             kRootNodeId,
                             PathComponent{"readme"},
                             ObjectFetchContext::getNullContext())
                         .get(0ms);

  EXPECT_EQ("README"_pc, found.name);
  EXPECT_EQ(mount.getFileInode("README"_relpath)->getNodeId(), found.ino);
  dispatcher.reclaim(found.ino, 1);
}

namespace {

struct FSKitDispatcherAppleDoubleTest : ::testing::Test {
  void initialize(bool allowAppleDouble) {
    mount.setMountProtocol(MountProtocol::FSKIT);
    mount.updateEdenConfig(
        {{"nfs:allow-apple-double", allowAppleDouble ? "true" : "false"}});
    FakeTreeBuilder builder;
    mount.initialize(builder);
    dispatcher =
        std::make_unique<FSKitDispatcherImpl>(mount.getEdenMount().get());
  }

  TestMount mount;
  std::unique_ptr<FSKitDispatcherImpl> dispatcher;
  ObjectFetchContextPtr context = ObjectFetchContext::getNullContext();
};

} // namespace

TEST_F(FSKitDispatcherAppleDoubleTest, rejectsNamesTheOverlayDiscards) {
  initialize(false);
  const PathComponent name{"._report"};

  EXPECT_THROW_ERRNO(
      dispatcher->create(kRootNodeId, name, 0644, context).get(0ms), EACCES);
  EXPECT_THROW_ERRNO(
      dispatcher->mkdir(kRootNodeId, name, 0755, context).get(0ms), EACCES);
  EXPECT_THROW_ERRNO(
      dispatcher->symlink(kRootNodeId, name, "target", context).get(0ms),
      EACCES);

  EXPECT_THROW_ERRNO(
      dispatcher->lookup(kRootNodeId, name, context).get(0ms), ENOENT);
}

TEST_F(FSKitDispatcherAppleDoubleTest, allowedNameSurvivesRemount) {
  initialize(true);
  auto [ino, st] =
      dispatcher->create(kRootNodeId, PathComponent{"._report"}, 0644, context)
          .get(0ms);
  dispatcher->reclaim(ino, 1);
  dispatcher.reset();

  mount.remount();

  EXPECT_TRUE(mount.hasFileAt("._report"));
}

TEST_F(FSKitDispatcherAppleDoubleTest, renameRejectsNamesTheOverlayDiscards) {
  initialize(false);
  auto [ino, st] =
      dispatcher->create(kRootNodeId, PathComponent{"report"}, 0644, context)
          .get(0ms);

  EXPECT_THROW_ERRNO(
      dispatcher
          ->rename(
              kRootNodeId,
              PathComponent{"report"},
              kRootNodeId,
              PathComponent{"._report"},
              context)
          .get(0ms),
      EACCES);

  EXPECT_TRUE(mount.hasFileAt("report"));
  EXPECT_FALSE(mount.hasFileAt("._report"));
  dispatcher->reclaim(ino, 1);
}

} // namespace facebook::eden
