/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#include "eden/fs/inodes/FSKitDispatcherImpl.h"

#include <algorithm>
#include <chrono>
#include <future>
#include <limits>
#include <optional>
#include <string>
#include <string_view>
#include <thread>
#include <tuple>
#include <vector>

#include <fb303/ServiceData.h>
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
#include "eden/fs/telemetry/EdenStats.h"
#include "eden/fs/testharness/FakeBackingStore.h"
#include "eden/fs/testharness/FakeTreeBuilder.h"
#include "eden/fs/testharness/TestMount.h"

using namespace std::chrono_literals;

namespace facebook::eden {

namespace {

constexpr std::chrono::seconds kWait{10};

// Only the entry count ends a page.
constexpr FSKitDispatcher::ReaddirBudget kNoByteBudget{
    std::numeric_limits<size_t>::max(),
    0};

constexpr size_t kLongNameCount = 300;

std::string longName(size_t index) {
  auto name = std::to_string(index);
  name.insert(0, 250 - name.size(), '0');
  return name;
}

/**
 * A page as one line per entry, sorted: what the attributes of the entry say,
 * or that it has none.
 */
std::vector<std::string> describe(const FSKitDispatcher::ReaddirRes& page) {
  std::vector<std::string> lines;
  for (const auto& entry : page.entries) {
    if (!entry.attributes) {
      lines.push_back(entry.name + " without attributes");
      continue;
    }
    const auto& st = *entry.attributes;
    if (st.st_ino != entry.ino.get()) {
      lines.push_back(entry.name + " with the attributes of another inode");
    } else if (S_ISDIR(st.st_mode)) {
      lines.push_back(entry.name + " directory");
    } else {
      lines.push_back(
          entry.name + (S_ISLNK(st.st_mode) ? " symlink " : " file ") +
          std::to_string(st.st_size));
    }
  }
  std::sort(lines.begin(), lines.end());
  return lines;
}

/** The directory "kinds" of the fixture, listed with attributes. */
std::vector<std::string> kindsListing() {
  return {
      ". without attributes",
      ".. without attributes",
      "a.txt file 1",
      "bb.txt file 2",
      "link symlink 5",
      "sub directory",
  };
}

class FSKitDispatcherTest : public ::testing::Test {
 protected:
  FSKitDispatcherTest() {
    mount_.setMountProtocol(MountProtocol::FSKIT);
    builder_.setFile("dir/committed.txt", "hello fskit\n");
    builder_.setFile("restricted/secret.txt", "secret\n");
    builder_.setDirIsRestricted("restricted");
    for (size_t i = 0; i < kLongNameCount; ++i) {
      // Each file has its own blob, so each stat fetches a size of its own.
      builder_.setFile("long/" + longName(i), longName(i));
    }
    builder_.setFile("kinds/a.txt", "a");
    builder_.setFile("kinds/bb.txt", "bb");
    builder_.setSymlink("kinds/link", "a.txt");
    builder_.setFile("kinds/sub/inner.txt", "inner");
    mount_.initialize(builder_);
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

  /**
   * get() for an entry-creating operation whose parent attributes the test
   * does not check.
   */
  std::tuple<InodeNumber, struct stat> getChild(
      ImmediateFuture<FSKitDispatcher::CreateRes>&& created) {
    const auto result = get(std::move(created));
    return {result.ino, result.attr};
  }

  InodeNumber rootIno() {
    return mount_.getEdenMount()->getRootInode()->getNodeId();
  }

  /** `dir` from the start, in one page, with attributes. */
  ImmediateFuture<FSKitDispatcher::ReaddirRes> listWithAttributes(
      const TreeInodePtr& dir) {
    return dispatcher_->readdir(
        dir->getNodeId(), 0, 100, kNoByteBudget, UINT64_MAX, context_);
  }

  InodeMap::InodeCounts loadedInodes() {
    return mount_.getEdenMount()->getInodeMap()->getInodeCounts();
  }

  struct ReaddirIndexCounters {
    int64_t hit;
    int64_t cached;
  };

  ReaddirIndexCounters readdirIndexCounters() {
    mount_.getServerState()->getStats()->flush();
    auto* data = facebook::fb303::ServiceData::get();
    return {
        data->getCounterIfExists("inodes.readdir_index_hit.sum").value_or(0),
        data->getCounterIfExists("inodes.readdir_index_cached.sum").value_or(0),
    };
  }

  FakeTreeBuilder builder_;
  TestMount mount_;
  std::unique_ptr<FSKitDispatcherImpl> dispatcher_;
  ObjectFetchContextPtr context_ = ObjectFetchContext::getNullContext();
};

} // namespace

TEST_F(FSKitDispatcherTest, unmountDuringTakeoverChannelSetup) {
  auto& mount = *mount_.getEdenMount();
  auto& faults = mount_.getServerState()->getFaultInjector();
  faults.injectBlock("failMountInitialization", ".*", /*count=*/1);
  auto takeover = std::async(std::launch::async, [&] {
    mount.takeoverFsKit(FSKitChannelData{}).get(kWait);
  });
  SCOPE_EXIT {
    faults.removeFault("failMountInitialization", ".*");
    faults.unblock("failMountInitialization", ".*");
  };
  ASSERT_TRUE(faults.waitUntilBlocked("failMountInitialization", kWait));

  EXPECT_TRUE(mount.getTakeoverRefusal(
      kSupportedCapabilities & ~TakeoverCapabilities::FSKIT));
  EXPECT_FALSE(mount.getTakeoverRefusal(
      kSupportedCapabilities | TakeoverCapabilities::FSKIT));
  auto unmount = mount.unmount({}).via(mount_.getServerExecutor().get());
  mount_.drainServerExecutor();
  EXPECT_FALSE(unmount.isReady());

  faults.unblockWithError(
      "failMountInitialization",
      ".*",
      folly::make_exception_wrapper<std::runtime_error>(
          "channel setup failed"));
  EXPECT_THROW(takeover.get(), std::runtime_error);
  EXPECT_NO_THROW(std::move(unmount).getVia(mount_.getServerExecutor().get()));
}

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

  auto page = get(dispatcher_->readdir(
      dirIno, 0, 100, kNoByteBudget, UINT64_MAX, context_));
  EXPECT_TRUE(page.isEof);
  EXPECT_EQ(1, page.verifier);
  // ".", "..", and the committed file.
  EXPECT_EQ(3, page.entries.size());
  EXPECT_EQ("committed.txt", page.entries.back().name);
  ASSERT_TRUE(page.entries.back().attributes.has_value());
  EXPECT_EQ(12, page.entries.back().attributes->st_size);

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
      auto page = get(dispatcher_->readdir(
          dirIno, offset, pageSize, kNoByteBudget, 0, context_));
      ASSERT_FALSE(page.entries.empty());
      if (!page.isEof) {
        EXPECT_EQ(pageSize, page.entries.size());
      }
      for (const auto& entry : page.entries) {
        names.push_back(entry.name);
      }
      // A listing that repeats entries must not loop forever.
      ASSERT_LE(names.size(), expected.size());
      offset = page.entries.back().cookie;
      isEof = page.isEof;
    }

    // The files are listed in inode-number order, after "." and "..".
    ASSERT_LE(2u, names.size());
    std::sort(names.begin() + 2, names.end());
    EXPECT_EQ(expected, names);
  }

  dispatcher_->reclaim(dirIno, 1);
}

TEST_F(FSKitDispatcherTest, readdirStatsOnlyTheEntriesWithinTheByteBudget) {
  std::vector<std::string> expected;
  for (size_t i = 0; i < kLongNameCount; ++i) {
    expected.push_back(longName(i));
  }
  expected.insert(expected.begin(), {".", ".."});
  auto [dirIno, dirStat, dirName] =
      get(dispatcher_->lookup(rootIno(), PathComponent{"long"}, context_));
  const auto loadedFiles = [&] {
    return mount_.getEdenMount()->getInodeMap()->getInodeCounts().fileCount;
  };
  const auto sizeFetches = [&] {
    return mount_.getBackingStore()->getAuxDataLookups().size();
  };

  // 256 of these entries cost more than the budget.
  const FSKitDispatcher::ReaddirBudget budget{64 << 10, 150};
  const auto nextEntryBytes = budget.entryBytes + longName(0).size();
  std::vector<std::string> names;
  FileOffset offset = 0;
  bool isEof = false;
  while (!isEof) {
    const auto loadedBefore = loadedFiles();
    const auto fetchesBefore = sizeFetches();
    auto page = get(dispatcher_->readdir(
        dirIno, offset, 256, budget, UINT64_MAX, context_));
    ASSERT_FALSE(page.entries.empty());

    size_t usedBytes = 0;
    size_t children = 0;
    for (const auto& entry : page.entries) {
      usedBytes += budget.entryBytes + entry.name.size();
      if (entry.name != "." && entry.name != "..") {
        ++children;
        EXPECT_TRUE(entry.attributes.has_value()) << entry.name;
      }
      names.push_back(entry.name);
    }
    EXPECT_LE(usedBytes, budget.bytes);
    if (!page.isEof) {
      // The budget ended the page, and not one entry too early.
      EXPECT_LT(page.entries.size(), 256u);
      EXPECT_GT(usedBytes + nextEntryBytes, budget.bytes);
    }
    // No child past the end of the page was loaded or stat'd.
    EXPECT_EQ(children, loadedFiles() - loadedBefore);
    EXPECT_EQ(children, sizeFetches() - fetchesBefore);

    // A listing that repeats entries must not loop forever.
    ASSERT_LE(names.size(), expected.size());
    offset = page.entries.back().cookie;
    isEof = page.isEof;
  }

  ASSERT_LE(2u, names.size());
  std::sort(names.begin() + 2, names.end());
  EXPECT_EQ(expected, names);

  dispatcher_->reclaim(dirIno, 1);
}

TEST_F(FSKitDispatcherTest, readdirReturnsOneEntryWhenTheBudgetHoldsNone) {
  auto [dirIno, dirStat, dirName] =
      get(dispatcher_->lookup(rootIno(), PathComponent{"dir"}, context_));

  std::vector<std::string> names;
  FileOffset offset = 0;
  bool isEof = false;
  // ".", ".." and the committed file, so three pages at most.
  for (int i = 0; i < 3 && !isEof; ++i) {
    auto page = get(dispatcher_->readdir(
        dirIno,
        offset,
        100,
        FSKitDispatcher::ReaddirBudget{0, 1},
        0,
        context_));
    ASSERT_EQ(1, page.entries.size());
    names.push_back(page.entries.back().name);
    offset = page.entries.back().cookie;
    isEof = page.isEof;
  }

  EXPECT_TRUE(isEof);
  EXPECT_EQ((std::vector<std::string>{".", "..", "committed.txt"}), names);

  dispatcher_->reclaim(dirIno, 1);
}

TEST_F(FSKitDispatcherTest, readdirReturnsTheAttributesOfLoadedChildren) {
  const auto kinds = mount_.getTreeInode("kinds");
  TestMount::loadAllInodes(kinds);
  const auto before = loadedInodes();

  const auto page = get(listWithAttributes(kinds));

  EXPECT_TRUE(page.isEof);
  EXPECT_EQ(kindsListing(), describe(page));
  const auto after = loadedInodes();
  EXPECT_EQ(before.fileCount, after.fileCount);
  EXPECT_EQ(before.treeCount, after.treeCount);
}

TEST_F(FSKitDispatcherTest, readdirLoadsAndStatsChildrenThatAreNotLoaded) {
  const auto kinds = mount_.getTreeInode("kinds");
  // One loaded child between children that are not.
  const auto loaded = mount_.getFileInode("kinds/bb.txt");
  const auto before = loadedInodes();

  const auto page = get(listWithAttributes(kinds));

  EXPECT_TRUE(page.isEof);
  EXPECT_EQ(kindsListing(), describe(page));
  // "a.txt" and "link" are file inodes, "sub" is a tree inode.
  const auto after = loadedInodes();
  EXPECT_EQ(2, after.fileCount - before.fileCount);
  EXPECT_EQ(1, after.treeCount - before.treeCount);
  // Unlike lookup(), the listing left no fs reference on a child.
  EXPECT_EQ(0u, mount_.getFileInode("kinds/a.txt")->debugGetFsRefcount());
  EXPECT_EQ(0u, loaded->debugGetFsRefcount());
  EXPECT_EQ(0u, mount_.getFileInode("kinds/link")->debugGetFsRefcount());
  EXPECT_EQ(0u, mount_.getTreeInode("kinds/sub")->debugGetFsRefcount());
}

TEST_F(FSKitDispatcherTest, readdirOmitsAttributesOfAChildThatFailsToLoad) {
  const auto kinds = mount_.getTreeInode("kinds");
  auto* subTree = builder_.getStoredTree("kinds/sub"_relpath);
  subTree->notReady();

  auto future =
      listWithAttributes(kinds).semi().via(mount_.getServerExecutor().get());
  mount_.drainServerExecutor();
  ASSERT_FALSE(future.isReady());
  subTree->triggerError(std::runtime_error("no such tree"));
  mount_.drainServerExecutor();
  const auto page = std::move(future).get(kWait);

  EXPECT_TRUE(page.isEof);
  auto expected = kindsListing();
  expected.back() = "sub without attributes";
  EXPECT_EQ(expected, describe(page));
}

TEST_F(FSKitDispatcherTest, loadChildrenFailsNamesThatChangedSinceTheListing) {
  const auto kinds = mount_.getTreeInode("kinds");
  // The four children as a listing reports them, "." and ".." skipped.
  const auto listed = get(dispatcher_->readdir(
      kinds->getNodeId(), 2, 100, kNoByteBudget, 0, context_));
  ASSERT_EQ(4, listed.entries.size());
  mount_.deleteFile("kinds/a.txt");
  mount_.addFile("kinds/a.txt", "another file");
  mount_.deleteFile("kinds/bb.txt");

  std::vector<std::pair<PathComponentPiece, InodeNumber>> wanted;
  for (const auto& entry : listed.entries) {
    wanted.emplace_back(PathComponentPiece{entry.name}, entry.ino);
  }
  auto children = kinds->fskitLoadChildren(wanted, context_);

  ASSERT_EQ(wanted.size(), children.size());
  std::vector<std::string> results;
  for (size_t i = 0; i < children.size(); ++i) {
    const auto& name = listed.entries[i].name;
    try {
      const auto child = get(std::move(children[i]));
      results.push_back(
          name +
          (child->getNodeId() == wanted[i].second ? " is the listed inode"
                                                  : " is another inode"));
    } catch (const std::system_error& error) {
      results.push_back(
          name + (error.code().value() == ESTALE ? " ESTALE" : " failed"));
    }
  }
  std::sort(results.begin(), results.end());
  EXPECT_EQ(
      (std::vector<std::string>{
          "a.txt ESTALE",
          "bb.txt ESTALE",
          "link is the listed inode",
          "sub is the listed inode",
      }),
      results);
}

TEST_F(FSKitDispatcherTest, readdirKeepsTheIndexAfterAPageTheBudgetEnds) {
  const auto dirIno = mount_.getTreeInode("long")->getNodeId();
  // 256 of these entries cost more than the budget.
  const FSKitDispatcher::ReaddirBudget budget{64 << 10, 150};
  const auto before = readdirIndexCounters();

  const auto first =
      get(dispatcher_->readdir(dirIno, 0, 256, budget, UINT64_MAX, context_));
  ASSERT_FALSE(first.isEof);
  ASSERT_LT(first.entries.size(), 256u);
  const auto afterFirst = readdirIndexCounters();
  EXPECT_EQ(1, afterFirst.cached - before.cached);
  EXPECT_EQ(0, afterFirst.hit - before.hit);

  const auto second = get(dispatcher_->readdir(
      dirIno, first.entries.back().cookie, 256, budget, UINT64_MAX, context_));
  EXPECT_TRUE(second.isEof);
  // The second page is served from the index that the first one cached.
  const auto afterSecond = readdirIndexCounters();
  EXPECT_EQ(1, afterSecond.cached - before.cached);
  EXPECT_EQ(1, afterSecond.hit - before.hit);
}

TEST_F(FSKitDispatcherTest, readdirRechecksRestrictedDirectory) {
  mount_.updateEdenConfig({{"acl:restricted-tree-ttl-seconds", "0"}});
  auto restricted = mount_.getTreeInode("restricted");
  ASSERT_TRUE(restricted->isRestricted());
  auto ino = restricted->getNodeId();
  auto treeId = restricted->getObjectId().value();

  mount_.getBackingStore()->setCheckPermissionResult(treeId, false);
  try {
    get(dispatcher_->readdir(ino, 0, 100, kNoByteBudget, 0, context_));
    FAIL() << "expected EACCES";
  } catch (const std::system_error& error) {
    EXPECT_EQ(EACCES, error.code().value());
  }

  mount_.getBackingStore()->setCheckPermissionResult(treeId, true);
  auto page =
      get(dispatcher_->readdir(ino, 0, 100, kNoByteBudget, 0, context_));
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
  auto listing =
      dispatcher_
          ->readdir(restricted->getNodeId(), 0, 100, kNoByteBudget, 0, context_)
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
  auto [ino, st] = getChild(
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

TEST_F(FSKitDispatcherTest, createAndRemoveReturnAttributes) {
  const auto dir =
      get(dispatcher_->mkdir(rootIno(), PathComponent{"d1"}, 0755, context_));
  EXPECT_EQ(rootIno().get(), dir.parent.st_ino);

  const auto file =
      get(dispatcher_->create(dir.ino, PathComponent{"a"}, 0644, context_));
  EXPECT_EQ(dir.ino.get(), file.parent.st_ino);
  // ".", ".." and the new file.
  EXPECT_EQ(3, file.parent.st_nlink);

  const auto afterUnlink =
      get(dispatcher_->unlink(dir.ino, PathComponent{"a"}, context_));
  EXPECT_EQ(file.ino.get(), afterUnlink.removed.st_ino);
  EXPECT_EQ(dir.ino.get(), afterUnlink.dir.st_ino);
  EXPECT_EQ(2, afterUnlink.dir.st_nlink);

  const auto rootBefore = get(dispatcher_->getattr(rootIno(), context_));
  const auto afterRmdir =
      get(dispatcher_->rmdir(rootIno(), PathComponent{"d1"}, context_));
  EXPECT_EQ(dir.ino.get(), afterRmdir.removed.st_ino);
  EXPECT_EQ(rootIno().get(), afterRmdir.dir.st_ino);
  EXPECT_EQ(rootBefore.st_nlink - 1, afterRmdir.dir.st_nlink);

  dispatcher_->reclaim(dir.ino, 1);
  dispatcher_->reclaim(file.ino, 1);
}

TEST_F(FSKitDispatcherTest, symlinkReadlink) {
  auto [ino, st] = getChild(dispatcher_->symlink(
      rootIno(), PathComponent{"link"}, "dir/committed.txt", context_));
  EXPECT_TRUE(S_ISLNK(st.st_mode));
  EXPECT_EQ("dir/committed.txt", get(dispatcher_->readlink(ino, context_)));

  dispatcher_->reclaim(ino, 1);
}

TEST_F(FSKitDispatcherTest, mknodSocket) {
  auto [ino, st] = getChild(dispatcher_->mknod(
      rootIno(), PathComponent{"socket"}, S_IFSOCK | 0600, 0, context_));
  EXPECT_TRUE(S_ISSOCK(st.st_mode));
  EXPECT_EQ(0600, st.st_mode & 07777);

  dispatcher_->reclaim(ino, 1);
}

TEST_F(FSKitDispatcherTest, privilegeBitsFollowNfsDispatcher) {
  constexpr mode_t kPrivilegeBits = S_ISUID | S_ISGID | S_ISVTX;

  auto [ino, st] = getChild(dispatcher_->create(
      rootIno(), PathComponent{"new.txt"}, kPrivilegeBits | 0644, context_));
  EXPECT_EQ(0644, st.st_mode & 07777);

  DesiredMetadata chmod;
  chmod.mode = kPrivilegeBits | 0644;
  auto postStat = get(dispatcher_->setattr(ino, chmod, context_));
  EXPECT_EQ(kPrivilegeBits | 0644, postStat.st_mode & 07777);

  dispatcher_->reclaim(ino, 1);
}

TEST_F(FSKitDispatcherTest, mkdirRenameRmdir) {
  auto [dirIno, dirStat] = getChild(
      dispatcher_->mkdir(rootIno(), PathComponent{"d1"}, 0755, context_));
  EXPECT_TRUE(S_ISDIR(dirStat.st_mode));

  auto [fileIno, fileStat] =
      getChild(dispatcher_->create(dirIno, PathComponent{"a"}, 0644, context_));
  const auto renamed = get(dispatcher_->rename(
      dirIno, PathComponent{"a"}, dirIno, PathComponent{"b"}, context_));
  EXPECT_EQ(fileIno.get(), renamed.moved.st_ino);
  EXPECT_EQ(dirIno.get(), renamed.fromDir.st_ino);
  EXPECT_EQ(dirIno.get(), renamed.toDir.st_ino);
  EXPECT_FALSE(renamed.replaced.has_value());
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
      "getBlobMetadata", ".*", std::system_error(EIO, std::generic_category()));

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

TEST_F(
    FSKitDispatcherTest,
    renameFailsBeforeRenamingWhenReplacedItemStatFails) {
  // Created through the dispatcher, so its size is in the overlay and the
  // stat of the moved item fetches nothing.
  auto [sourceIno, sourceStat] = getChild(
      dispatcher_->create(rootIno(), PathComponent{"a"}, 0644, context_));
  const auto dir = mount_.getTreeInode("dir");
  // Never stat'd, so the stat of the replaced item has to fetch its size.
  const auto replacedIno =
      mount_.getFileInode("dir/committed.txt")->getNodeId();
  mount_.getServerState()->getFaultInjector().injectError(
      "getBlobMetadata", ".*", std::system_error(EIO, std::generic_category()));

  try {
    get(dispatcher_->rename(
        rootIno(),
        PathComponent{"a"},
        dir->getNodeId(),
        PathComponent{"committed.txt"},
        context_));
    FAIL() << "expected the stat of the replaced item to fail";
  } catch (const std::system_error& error) {
    EXPECT_EQ(EIO, error.code().value());
  }
  EXPECT_EQ(sourceIno, mount_.getRootInode()->getChildInodeNumber("a"_pc));
  EXPECT_EQ(replacedIno, dir->getChildInodeNumber("committed.txt"_pc));

  dispatcher_->reclaim(sourceIno, 1);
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
  ASSERT_TRUE(renamed.replaced.has_value());
  EXPECT_EQ(targetIno.get(), renamed.replaced->st_ino);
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
  auto [dirIno, dirStat] = getChild(
      dispatcher_->mkdir(rootIno(), PathComponent{"d1"}, 0755, context_));
  auto [fileIno, fileStat] =
      getChild(dispatcher_->create(dirIno, PathComponent{"a"}, 0644, context_));
  auto [replacedIno, replacedStat] =
      getChild(dispatcher_->create(dirIno, PathComponent{"b"}, 0644, context_));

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
  auto [srcDirIno, srcDirStat] = getChild(
      dispatcher_->mkdir(rootIno(), PathComponent{"src"}, 0755, context_));
  auto [nonEmptyIno, nonEmptyStat] = getChild(
      dispatcher_->mkdir(rootIno(), PathComponent{"nonempty"}, 0755, context_));
  auto [innerIno, innerStat] = getChild(
      dispatcher_->create(nonEmptyIno, PathComponent{"f"}, 0644, context_));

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
    builder.setFile("dir/file.txt", kContents);
    builder.setFile("restricted/file.txt", kContents);
    builder.setDirIsRestricted("restricted");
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

  std::optional<FSKitDispatcher::LookupRes> lookupIfExists(
      InodeNumber dir,
      std::string_view name) {
    return dispatcher
        ->lookupIfExists(
            dir, PathComponent{name}, ObjectFetchContext::getNullContext())
        .get(0ms);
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

TEST(FSKitDispatcherCaseTest, renameChangesTheSpellingOfAName) {
  TestMount mount{CaseSensitivity::Insensitive};
  mount.setMountProtocol(MountProtocol::FSKIT);
  FakeTreeBuilder builder;
  builder.setFile("README", kContents);
  mount.initialize(builder);
  FSKitDispatcherImpl dispatcher{mount.getEdenMount().get()};
  const auto& context = ObjectFetchContext::getNullContext();
  const auto file = mount.getFileInode("README"_relpath)->getNodeId();

  // The destination name holds the source itself, so the rename replaces no
  // item.
  const auto renamed = dispatcher
                           .rename(
                               kRootNodeId,
                               PathComponent{"README"},
                               kRootNodeId,
                               PathComponent{"readme"},
                               context)
                           .get(0ms);

  EXPECT_EQ(file.get(), renamed.moved.st_ino);
  EXPECT_FALSE(renamed.replaced.has_value());
  const auto found =
      dispatcher.lookup(kRootNodeId, PathComponent{"README"}, context).get(0ms);
  EXPECT_EQ("readme"_pc, found.name);
  EXPECT_EQ(file, found.ino);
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
  const auto ino =
      dispatcher->create(kRootNodeId, PathComponent{"._report"}, 0644, context)
          .get(0ms)
          .ino;
  dispatcher->reclaim(ino, 1);
  dispatcher.reset();

  mount.remount();

  EXPECT_TRUE(mount.hasFileAt("._report"));
}

TEST_F(FSKitDispatcherAppleDoubleTest, renameRejectsNamesTheOverlayDiscards) {
  initialize(false);
  const auto ino =
      dispatcher->create(kRootNodeId, PathComponent{"report"}, 0644, context)
          .get(0ms)
          .ino;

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

TEST_F(FSKitDispatcherImplTest, setattrOfDirectoryReportsItsLinkCount) {
  const auto dir = mount.getTreeInode("dir"_relpath)->getNodeId();
  DesiredMetadata mode;
  mode.mode = S_IFDIR | 0755;
  const auto st =
      dispatcher->setattr(dir, mode, ObjectFetchContext::getNullContext())
          .get(0ms);
  // dir/file.txt plus "." and "..".
  EXPECT_EQ(3, st.st_nlink);
}

TEST_F(FSKitDispatcherImplTest, refusesFseventsdLogDirectoryAtTheRoot) {
  const auto& context = ObjectFetchContext::getNullContext();
  const PathComponent name{".fseventsd"};

  EXPECT_THROW_ERRNO(
      dispatcher->mkdir(kRootNodeId, name, 0700, context).get(0ms), EACCES);
  EXPECT_FALSE(lookupIfExists(kRootNodeId, ".fseventsd").has_value());

  // fseventsd keeps its log only at the root of a volume.
  const auto dir = mount.getTreeInode("dir"_relpath)->getNodeId();
  const auto created = dispatcher->mkdir(dir, name, 0700, context).get(0ms);
  EXPECT_TRUE(S_ISDIR(created.attr.st_mode));
  dispatcher->reclaim(created.ino, 1);
}

TEST_F(FSKitDispatcherImplTest, lookupIfExistsReportsMissingNameAsEmpty) {
  EXPECT_FALSE(lookupIfExists(kRootNodeId, "missing").has_value());

  auto found = lookupIfExists(kRootNodeId, "file.txt");
  ASSERT_TRUE(found.has_value());
  auto file = mount.getFileInode("file.txt"_relpath);
  EXPECT_EQ(file->getNodeId(), found->ino);
  EXPECT_EQ(1u, file->debugGetFsRefcount());
}

TEST_F(FSKitDispatcherImplTest, lookupIfExistsResolvesDotEdenOutsideRoot) {
  auto dir = mount.getTreeInode("dir"_relpath)->getNodeId();
  auto found = lookupIfExists(dir, ".eden");
  ASSERT_TRUE(found.has_value());
  auto thisDir = mount.getInode(".eden/this-dir"_relpath);
  EXPECT_EQ(thisDir->getNodeId(), found->ino);
  EXPECT_EQ(".eden"_pc, found->name);
}

TEST_F(FSKitDispatcherImplTest, lookupIfExistsLeavesRestrictedDirToLookup) {
  // A restricted directory rechecks permission before its entries are
  // consulted, so a miss comes back as getOrLoadChild's error.
  auto restricted = mount.getTreeInode("restricted"_relpath)->getNodeId();
  EXPECT_THROW_ERRNO(lookupIfExists(restricted, "missing"), ENOENT);
}

} // namespace facebook::eden
