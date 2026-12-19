/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#include "eden/fs/testharness/FakeBackingStore.h"

#include <folly/Varint.h>
#include <folly/coro/BlockingWait.h>
#include <folly/coro/Collect.h>
#include <folly/coro/GtestHelpers.h>
#include <folly/coro/Invoke.h>
#include <folly/coro/Task.h>
#include <folly/coro/Timeout.h>
#include <folly/executors/CPUThreadPoolExecutor.h>
#include <folly/executors/GlobalExecutor.h>
#include <folly/executors/ManualExecutor.h>
#include <folly/io/Cursor.h>
#include <folly/io/IOBuf.h>
#include <folly/testing/TestUtil.h>
#include <folly/testing/TestUtils.h>
#include <gtest/gtest.h>
#include <limits>

#include "eden/common/utils/CaseSensitivity.h"
#include "eden/common/utils/FaultInjector.h"
#include "eden/common/utils/PathFuncs.h"
#include "eden/fs/config/ReloadableConfig.h"
#include "eden/fs/model/TestOps.h"
#include "eden/fs/store/BackingStoreLogger.h"
#include "eden/fs/store/FilteredBackingStore.h"
#include "eden/fs/store/ObjectStore.h"
#include "eden/fs/store/TreeCache.h"
#include "eden/fs/store/WalkDetector.h"
#include "eden/fs/store/filter/HgSparseFilter.h"
#include "eden/fs/store/sl/SaplingBackingStore.h"
#include "eden/fs/store/sl/SaplingBackingStoreOptions.h"
#include "eden/fs/store/sl/SaplingObjectId.h"
#include "eden/fs/telemetry/EdenFsEventsLogger.h"
#include "eden/fs/telemetry/EdenStats.h"
#include "eden/fs/telemetry/ErrorLogger.h"
#include "eden/fs/testharness/FakeFilter.h"
#include "eden/fs/testharness/HgRepo.h"
#include "eden/fs/testharness/TestUtil.h"

namespace facebook::eden {

using namespace std::literals::chrono_literals;
using folly::io::Cursor;

const char kTestFilter1[] = "V1:foo";
const char kTestFilter2[] = "V1:football2";
const char kTestFilter3[] = "V2:football3";
const char kTestFilter4Legacy[] = "Legacy:shouldFilterZeroObjects";
const char kTestFilter4V1[] = "V1:shouldFilterZeroObjects";
const char kTestFilter5[] = "V1:bazbar";
const char kTestFilter6[] =
    "\
[include]\n\
*\n\
[exclude]\n\
foo\n\
dir2/README\n\
filtered_out";

struct TestRepo {
  folly::test::TemporaryDirectory testDir{"eden_filtered_backing_store_test"};
  AbsolutePath testPath = canonicalPath(testDir.path().string());
  HgRepo repo{testPath + "repo"_pc};
  RootId commit1;
  Hash20 manifest1;

  TestRepo() {
    repo.hgInit(testPath + "cache"_pc);

    // Filtered out by kTestFilter6
    repo.mkdir("foo");
    repo.writeFile("foo/bar.txt", "filtered out\n");
    repo.mkdir("dir2");
    repo.writeFile("dir2/README", "filtered out again\n");
    repo.writeFile("filtered_out", "filtered out last\n");

    // Not filtered out by kTestFilter6
    repo.mkdir("src");
    repo.writeFile("src/hello.txt", "world\n");
    repo.writeFile("foo.txt", "foo\n");
    repo.writeFile("bar.txt", "bar\n");
    repo.writeFile("filter", kTestFilter6);
    repo.hg("add");
    commit1 = repo.commit("Initial commit");
    manifest1 = repo.getManifestForCommit(commit1);
  }
};

struct FilteredBackingStoreTestBase : TestRepo, ::testing::Test {
  std::shared_ptr<EdenConfig> testEdenConfig =
      EdenConfig::createTestEdenConfig();
  std::shared_ptr<ReloadableConfig> edenConfig{
      std::make_shared<ReloadableConfig>(testEdenConfig)};
};

class FakeSubstringFilteredBackingStoreTest
    : public FilteredBackingStoreTestBase {
 protected:
  void SetUp() override {
    wrappedStore_ = std::make_shared<FakeBackingStore>();
    auto fakeFilter = std::make_unique<FakeSubstringFilter>();
    filteredStore_ = std::make_shared<FilteredBackingStore>(
        wrappedStore_, std::move(fakeFilter), edenConfig);
  }

  void TearDown() override {
    filteredStore_.reset();
  }

  std::shared_ptr<FakeBackingStore> wrappedStore_;
  std::shared_ptr<FilteredBackingStore> filteredStore_;
};

class FakePrefixFilteredBackingStoreTest : public FilteredBackingStoreTestBase {
 protected:
  void SetUp() override {
    wrappedStore_ = std::make_shared<FakeBackingStore>();
    auto fakeFilter = std::make_unique<FakePrefixFilter>();
    filteredStore_ = std::make_shared<FilteredBackingStore>(
        wrappedStore_, std::move(fakeFilter), edenConfig);
  }

  void TearDown() override {
    filteredStore_.reset();
  }

  std::shared_ptr<FakeBackingStore> wrappedStore_;
  std::shared_ptr<FilteredBackingStore> filteredStore_;
};

struct SaplingFilteredBackingStoreTest : FilteredBackingStoreTestBase {
  SaplingFilteredBackingStoreTest() = default;

  void SetUp() override {
    auto hgFilter = std::make_unique<HgSparseFilter>(repo.path().copy());
    filteredStoreFFI_ = std::make_shared<FilteredBackingStore>(
        wrappedStore_, std::move(hgFilter), edenConfig);
  }

  void TearDown() override {
    filteredStoreFFI_.reset();
  }

  EdenStatsPtr stats{makeRefPtr<EdenStats>()};

  std::shared_ptr<FilteredBackingStore> filteredStoreFFI_;

  FaultInjector faultInjector{/*enabled=*/false};

  std::unique_ptr<SaplingBackingStoreOptions> runtimeOptions =
      std::make_unique<SaplingBackingStoreOptions>();

  // Use a real executor so coroutine tests don't trip the coro::Task
  // DCHECK on InlineExecutor (Task.h:470). See D98178331.
  folly::CPUThreadPoolExecutor executor_{1};

  ErrorLogger noopErrorLogger{};

  std::shared_ptr<SaplingBackingStore> wrappedStore_{
      std::make_shared<SaplingBackingStore>(
          repo.path(),
          kPathMapDefaultCaseSensitive,
          stats.copy(),
          &executor_,
          edenConfig,
          std::move(runtimeOptions),
          std::make_shared<EdenFsEventsLogger>(nullptr),
          /*errorLogger=*/noopErrorLogger,
          std::make_unique<BackingStoreLogger>(),
          &faultInjector)};
};

/**
 * Helper function to get blob contents as a string.
 *
 * We unfortunately can't use moveToFbString() or coalesce() since the Blob's
 * contents are always const.
 */
std::string blobContents(const Blob& blob) {
  Cursor c(&blob.getContents());
  return c.readFixedString(blob.getContents().computeChainDataLength());
}

CO_TEST_F(FakeSubstringFilteredBackingStoreTest, getNonExistent) {
  // getRootTree()/getTree()/getBlob() should fail with a domain_error
  // when called on non-existent objects.
  auto rootResult =
      co_await folly::coro::co_awaitTry(filteredStore_->co_getRootTree(
          RootId{FilteredBackingStore::createFilteredRootId("1", kTestFilter1)},
          ObjectFetchContext::getNullContext()));
  EXPECT_TRUE(
      rootResult.template hasException<std::domain_error>() &&
      folly::StringPiece{rootResult.exception().what()}.find(
          "commit 1 not found") != folly::StringPiece::npos);

  auto id = makeTestId("1");
  auto blobFilterId =
      FilteredObjectId(id, FilteredObjectIdType::OBJECT_TYPE_BLOB);
  EXPECT_THROW_RE(
      filteredStore_->getBlob(
          blobFilterId.oid(), ObjectFetchContext::getNullContext()),
      std::domain_error,
      "blob 0.*1 not found");
  auto relPath = RelativePathPiece{"foo/bar"};
  auto treeFilterId = FilteredObjectId(relPath, kTestFilter1, id);
  EXPECT_THROW_RE(
      filteredStore_->getTree(
          treeFilterId.oid(), ObjectFetchContext::getNullContext()),
      std::domain_error,
      "tree 0.*1 not found");
}

TEST_F(
    FakeSubstringFilteredBackingStoreTest,
    checkPermissionUnwrapsFilteredTreeId) {
  testEdenConfig->restrictedTreeTtlSeconds.setValue(
      0, ConfigSourceType::UserConfig, true);
  auto stats = makeRefPtr<EdenStats>();
  auto objectStore = ObjectStore::create(
      filteredStore_,
      TreeCache::create(edenConfig, stats.copy()),
      stats.copy(),
      nullptr,
      nullptr,
      edenConfig,
      CaseSensitivity::Sensitive,
      folly::getGlobalCPUExecutor());

  auto rawManifestId = makeTestId("1");
  auto filteredTreeId = ObjectId{FilteredObjectId{
      RelativePathPiece{"src/restricted"}, kTestFilter1, rawManifestId}
                                     .oid()};
  wrappedStore_->setCheckPermissionResult(rawManifestId, false);

  auto hasAccess = objectStore
                       ->checkPermissionIfExpired(
                           filteredTreeId, std::chrono::steady_clock::now())
                       .get(0ms);

  EXPECT_FALSE(hasAccess);
  EXPECT_EQ(1, wrappedStore_->getCheckPermissionCount(rawManifestId));
  EXPECT_EQ(0, wrappedStore_->getCheckPermissionCount(filteredTreeId));
}

TEST_F(FakeSubstringFilteredBackingStoreTest, getBlob) {
  // Add a blob to the tree
  auto id = makeTestId("1");
  auto filteredId = ObjectId{
      FilteredObjectId{id, FilteredObjectIdType::OBJECT_TYPE_BLOB}.oid()};
  auto* storedBlob = wrappedStore_->putBlob(id, "foobar");
  EXPECT_EQ("foobar", blobContents(storedBlob->get()));

  auto executor = folly::ManualExecutor();

  // The blob is not ready yet, so calling getBlob() should yield not-ready
  // Future objects.
  auto future1 =
      filteredStore_->getBlob(filteredId, ObjectFetchContext::getNullContext())
          .via(&executor);
  EXPECT_FALSE(future1.isReady());
  auto future2 =
      filteredStore_->getBlob(filteredId, ObjectFetchContext::getNullContext())
          .via(&executor);
  EXPECT_FALSE(future2.isReady());

  // Calling trigger() should make the pending futures ready.
  storedBlob->trigger();
  executor.drain();
  ASSERT_TRUE(future1.isReady());
  ASSERT_TRUE(future2.isReady());
  EXPECT_EQ("foobar", blobContents(*std::move(future1).get(0ms).blob));
  EXPECT_EQ("foobar", blobContents(*std::move(future2).get(0ms).blob));

  // But subsequent calls to getBlob() should still yield unready futures.
  auto future3 =
      filteredStore_->getBlob(filteredId, ObjectFetchContext::getNullContext())
          .via(&executor);
  EXPECT_FALSE(future3.isReady());
  auto future4 =
      filteredStore_->getBlob(filteredId, ObjectFetchContext::getNullContext())
          .via(&executor);
  EXPECT_FALSE(future4.isReady());
  bool future4Failed = false;
  folly::exception_wrapper future4Error;

  std::move(future4)
      .via(&executor)
      .thenValue([](auto&&) { FAIL() << "future4 should not succeed\n"; })
      .thenError([&](const folly::exception_wrapper& ew) {
        future4Failed = true;
        future4Error = ew;
      });

  executor.drain();
  // Calling triggerError() should fail pending futures
  storedBlob->triggerError(std::logic_error("does not compute"));
  executor.drain();

  ASSERT_TRUE(future3.isReady());
  EXPECT_THROW_RE(
      std::move(future3).get(0ms), std::logic_error, "does not compute");
  ASSERT_TRUE(future4Failed);
  EXPECT_THROW_RE(
      future4Error.throw_exception(), std::logic_error, "does not compute");

  // Calling setReady() should make the pending futures ready, as well
  // as all subsequent Futures returned by getBlob()
  auto future5 =
      filteredStore_->getBlob(filteredId, ObjectFetchContext::getNullContext())
          .via(&executor);
  EXPECT_FALSE(future5.isReady());

  storedBlob->setReady();
  executor.drain();
  ASSERT_TRUE(future5.isReady());
  EXPECT_EQ("foobar", blobContents(*std::move(future5).get(0ms).blob));

  // Subsequent calls to getBlob() should return Futures that are immediately
  // ready since we called setReady() above.
  auto future6 =
      filteredStore_->getBlob(filteredId, ObjectFetchContext::getNullContext())
          .via(&executor);
  executor.drain();
  ASSERT_TRUE(future6.isReady());
  EXPECT_EQ("foobar", blobContents(*std::move(future6).get(0ms).blob));
}

CO_TEST_F(FakeSubstringFilteredBackingStoreTest, co_getBlobMetadata) {
  auto id = makeTestId("1");
  auto filteredId = ObjectId{
      FilteredObjectId{id, FilteredObjectIdType::OBJECT_TYPE_BLOB}.oid()};
  auto* storedBlob = wrappedStore_->putBlob(id, "foobar");
  storedBlob->setReady();

  auto result = co_await filteredStore_->co_getBlobMetadata(
      filteredId,
      METADATA_SIZE | METADATA_SHA1,
      ObjectFetchContext::getNullContext());

  EXPECT_EQ(result.metadata.size, 6);
  EXPECT_EQ(
      result.metadata.sha1,
      Hash20::sha1(folly::ByteRange{folly::StringPiece{"foobar"}}));
}

TEST_F(FakeSubstringFilteredBackingStoreTest, getTree) {
  // Populate some files in the store
  auto [runme, runme_id] =
      wrappedStore_->putBlob("#!/bin/sh\necho 'hello world!'\n");
  auto foo_id = makeTestId("f00");
  (void)wrappedStore_->putBlob(foo_id, "this is foo\n");
  auto [bar, bar_id] = wrappedStore_->putBlob("barbarbarbar\n");

  // Populate a couple directories as well
  auto* dir1 = wrappedStore_->putTree(
      makeTestId("abc"),
      {
          // "foo" will be filtered once the filter is applied
          {"foo", foo_id},
          {"runme", runme_id, FakeBlobType::EXECUTABLE_FILE},
      });
  EXPECT_EQ(makeTestId("abc"), dir1->get().getObjectId());
  auto* dir2 = wrappedStore_->putTree(
      {{"README", wrappedStore_->putBlob("docs go here")}});

  // Create a root directory and populate the root tree
  auto rootId = makeTestId("10101010");
  auto treeId = FilteredObjectId(RelativePath{""}, kTestFilter1, rootId);
  const auto& treeOID = treeId.oid();
  auto* rootDir = wrappedStore_->putTree(
      rootId,
      {
          {"bar", bar_id},
          {"dir1", dir1},
          {"readonly", dir2},
          {"zzz", foo_id, FakeBlobType::REGULAR_FILE},
          // this "foo" will also be filtered once the filter is applied.
          {"foo", foo_id, FakeBlobType::REGULAR_FILE},
      });

  // Try getting the root tree but fail it with triggerError()
  auto future1 =
      filteredStore_->getTree(treeOID, ObjectFetchContext::getNullContext());
  EXPECT_FALSE(future1.isReady());
  rootDir->triggerError(std::runtime_error("cosmic rays"));
  EXPECT_THROW_RE(
      std::move(future1).get(0ms), std::runtime_error, "cosmic rays");

  // Now try using trigger()
  auto future2 =
      filteredStore_->getTree(treeOID, ObjectFetchContext::getNullContext());
  EXPECT_FALSE(future2.isReady());
  auto future3 =
      filteredStore_->getTree(treeOID, ObjectFetchContext::getNullContext());
  EXPECT_FALSE(future3.isReady());
  rootDir->trigger();

  // Get the root tree object from the future
  auto tree2 = std::move(future2).get(0ms).tree;
  EXPECT_EQ(treeOID, tree2->getObjectId());
  EXPECT_EQ(4, tree2->size());

  // Get the tree entries for the root tree
  auto [barName, barTreeEntry] = *tree2->find("bar"_pc);
  auto [dir1Name, dir1TreeEntry] = *tree2->find("dir1"_pc);
  auto [readonlyName, readonlyTreeEntry] = *tree2->find("readonly"_pc);
  auto [zzzName, zzzTreeEntry] = *tree2->find("zzz"_pc);

  // We expect foo to be filtered from the root tree
  auto fooFindRes = tree2->find("foo"_pc);
  EXPECT_EQ(fooFindRes, tree2->cend());

  // Get the subtree for dir1
  auto dir1FOID = FilteredObjectId(
      RelativePath{"dir1"}, kTestFilter1, dir1->get().getObjectId());
  auto subTreefuture = filteredStore_->getTree(
      dir1FOID.oid(), ObjectFetchContext::getNullContext());
  dir1->trigger();
  auto subTree = std::move(subTreefuture).get(0ms).tree;

  // We expect runme to exist in the subtree
  auto [runmeName, runmeTreeEntry] = *subTree->find("runme"_pc);
  EXPECT_EQ("runme"_pc, runmeName);
  auto runmeFOID =
      FilteredObjectId(runme_id, FilteredObjectIdType::OBJECT_TYPE_BLOB);
  if (folly::kIsWindows) {
    // Windows executables show up as regular files
    EXPECT_EQ(TreeEntryType::REGULAR_FILE, runmeTreeEntry.getType());
  } else {
    EXPECT_EQ(TreeEntryType::EXECUTABLE_FILE, runmeTreeEntry.getType());
  }
  EXPECT_EQ(runmeFOID.oid(), runmeTreeEntry.getObjectId());

  // We don't expect foo to be in the subtree. It should be filtered out.
  EXPECT_EQ(subTree->find("foo"_pc), subTree->cend());

  // Finally, test that all other entries in the root tree are valid.
  EXPECT_EQ("bar"_pc, barName);
  auto barFOID =
      FilteredObjectId(bar_id, FilteredObjectIdType::OBJECT_TYPE_BLOB);
  EXPECT_EQ(barFOID.oid(), barTreeEntry.getObjectId());
  EXPECT_EQ(TreeEntryType::REGULAR_FILE, barTreeEntry.getType());

  EXPECT_EQ("dir1"_pc, dir1Name);
  EXPECT_EQ(dir1FOID.oid(), dir1TreeEntry.getObjectId());
  EXPECT_EQ(TreeEntryType::TREE, dir1TreeEntry.getType());

  EXPECT_EQ("readonly"_pc, readonlyName);
  auto dir2FOID = FilteredObjectId{
      RelativePath{"readonly"}, kTestFilter1, dir2->get().getObjectId()};
  EXPECT_EQ(dir2FOID.oid(), readonlyTreeEntry.getObjectId());
  // TreeEntry objects only tracking the owner executable bit, so even though
  // we input the permissions as 0500 above this really ends up returning 0755
  EXPECT_EQ(TreeEntryType::TREE, readonlyTreeEntry.getType());

  EXPECT_EQ("zzz"_pc, zzzName);
  auto zzzFOID =
      FilteredObjectId{foo_id, FilteredObjectIdType::OBJECT_TYPE_BLOB};
  EXPECT_EQ(zzzFOID.oid(), zzzTreeEntry.getObjectId());
  EXPECT_EQ(TreeEntryType::REGULAR_FILE, zzzTreeEntry.getType());

  // We expect future3 to also contain the root tree object
  EXPECT_EQ(treeOID, std::move(future3).get(0ms).tree->getObjectId());

  // Now try using setReady()
  auto future4 =
      filteredStore_->getTree(treeOID, ObjectFetchContext::getNullContext());
  EXPECT_FALSE(future4.isReady());
  rootDir->setReady();
  EXPECT_EQ(treeOID, std::move(future4).get(0ms).tree->getObjectId());

  auto future5 =
      filteredStore_->getTree(treeOID, ObjectFetchContext::getNullContext());
  EXPECT_EQ(treeOID, std::move(future5).get(0ms).tree->getObjectId());
}

CO_TEST_F(FakeSubstringFilteredBackingStoreTest, treeEntryHasAclPreserved) {
  Tree::container aclChildEntries{kPathMapDefaultCaseSensitive};
  auto aclChildTree = Tree{
      std::move(aclChildEntries), makeTestId("3004"), AclRootState::AclRoot};
  auto rootId = makeTestId("3003");
  auto filteredRootId =
      FilteredObjectId(RelativePath{""}, kTestFilter1, rootId);
  auto* rootDir = wrappedStore_->putTree(rootId, {{"acl_dir", aclChildTree}});
  if (rootDir == nullptr) {
    ADD_FAILURE() << "failed to create root tree";
    co_return;
  }

  auto future = filteredStore_->getTree(
      filteredRootId.oid(), ObjectFetchContext::getNullContext());
  rootDir->trigger();
  auto filteredTree = std::move(future).get(0ms).tree;
  auto aclDir = filteredTree->find("acl_dir"_pc);

  CO_ASSERT_NE(aclDir, filteredTree->cend());
  EXPECT_EQ(aclDir->second.hasACL(), std::optional<bool>{true});
}

CO_TEST_F(FakeSubstringFilteredBackingStoreTest, getRootTree) {
  // Set up one commit with a root tree
  auto dir1Id = makeTestId("abc");
  auto dir1FOID = FilteredObjectId(RelativePath{""}, kTestFilter1, dir1Id);
  auto* dir1 = wrappedStore_->putTree(
      dir1Id, {{"foo", wrappedStore_->putBlob("foo\n")}});
  auto* commit1 = wrappedStore_->putCommit(RootId{"1"}, dir1);
  // Set up a second commit, but don't actually add the tree object for this
  // one
  auto* commit2 = wrappedStore_->putCommit(RootId{"2"}, makeTestId("3"));

  auto filteredRoot1 =
      RootId{FilteredBackingStore::createFilteredRootId("1", kTestFilter1)};
  auto filteredRoot2 =
      RootId{FilteredBackingStore::createFilteredRootId("2", kTestFilter1)};

  // Test 1: a successful root tree fetch — trigger commit, then dir, in order.
  {
    auto getTask = folly::coro::co_invoke(
        [&]() -> folly::coro::movable_task<BackingStore::GetRootTreeResult> {
          co_return co_await filteredStore_->co_getRootTree(
              filteredRoot1, ObjectFetchContext::getNullContext());
        });
    auto triggerTask =
        folly::coro::co_invoke([&]() -> folly::coro::movable_task<void> {
          // Yield to let getTask suspend on commit1's promise.
          co_await folly::coro::co_reschedule_on_current_executor;
          commit1->trigger();
          // Yield to let getTask suspend on dir1's promise.
          co_await folly::coro::co_reschedule_on_current_executor;
          dir1->trigger();
        });
    auto [result, _] = co_await folly::coro::collectAll(
        std::move(getTask), std::move(triggerTask));
    EXPECT_EQ(dir1FOID.oid(), result.treeId);
  }

  // Test 2: a commit-level error propagates.
  {
    auto getTask = folly::coro::co_invoke(
        [&]() -> folly::coro::movable_task<
                  folly::Try<BackingStore::GetRootTreeResult>> {
          co_return co_await folly::coro::co_awaitTry(
              filteredStore_->co_getRootTree(
                  filteredRoot1, ObjectFetchContext::getNullContext()));
        });
    auto triggerTask =
        folly::coro::co_invoke([&]() -> folly::coro::movable_task<void> {
          co_await folly::coro::co_reschedule_on_current_executor;
          commit1->triggerError(std::runtime_error("bad luck"));
        });
    auto [result, _] = co_await folly::coro::collectAll(
        std::move(getTask), std::move(triggerTask));
    EXPECT_TRUE(result.template hasException<std::runtime_error>());
    EXPECT_TRUE(
        folly::StringPiece{result.exception().what()}.find("bad luck") !=
        folly::StringPiece::npos);
  }

  // Test 3: a directory-level error propagates after the commit succeeds.
  {
    auto getTask = folly::coro::co_invoke(
        [&]() -> folly::coro::movable_task<
                  folly::Try<BackingStore::GetRootTreeResult>> {
          co_return co_await folly::coro::co_awaitTry(
              filteredStore_->co_getRootTree(
                  filteredRoot1, ObjectFetchContext::getNullContext()));
        });
    auto triggerTask =
        folly::coro::co_invoke([&]() -> folly::coro::movable_task<void> {
          co_await folly::coro::co_reschedule_on_current_executor;
          commit1->trigger();
          co_await folly::coro::co_reschedule_on_current_executor;
          dir1->triggerError(std::runtime_error("PC Load Letter"));
        });
    auto [result, _] = co_await folly::coro::collectAll(
        std::move(getTask), std::move(triggerTask));
    EXPECT_TRUE(result.template hasException<std::runtime_error>());
    EXPECT_TRUE(
        folly::StringPiece{result.exception().what()}.find("PC Load Letter") !=
        folly::StringPiece::npos);
  }

  // Test 4: triggering commit2 (whose tree was never added) results in a
  // tree-not-found error.
  {
    auto getTask = folly::coro::co_invoke(
        [&]() -> folly::coro::movable_task<
                  folly::Try<BackingStore::GetRootTreeResult>> {
          co_return co_await folly::coro::co_awaitTry(
              filteredStore_->co_getRootTree(
                  filteredRoot2, ObjectFetchContext::getNullContext()));
        });
    auto triggerTask =
        folly::coro::co_invoke([&]() -> folly::coro::movable_task<void> {
          co_await folly::coro::co_reschedule_on_current_executor;
          commit2->trigger();
        });
    auto [result, _] = co_await folly::coro::collectAll(
        std::move(getTask), std::move(triggerTask));
    EXPECT_TRUE(result.template hasException<std::domain_error>());
    EXPECT_TRUE(
        folly::StringPiece{result.exception().what()}.find("not found") !=
        folly::StringPiece::npos);
  }
}

CO_TEST_F(FakeSubstringFilteredBackingStoreTest, testCompareBlobObjectsById) {
  // Populate some blobs for testing.
  //
  // NOTE: FakeBackingStore is very dumb and implements its
  // compareObjectsById function as a bytewise comparison of ids. Therefore,
  // in order for two blobs to be equal, their ids (NOT their contents) need
  // to be equal.
  auto foobarId = makeTestId("f00");
  (void)wrappedStore_->putBlob(foobarId, "foobar");
  auto footballId = makeTestId("f001ba11");
  (void)wrappedStore_->putBlob(footballId, "football");

  // populate some trees
  auto rootDirId = makeTestId("f00d");
  auto* rootDirTree = wrappedStore_->putTree(
      rootDirId,
      {
          {"foobar1", foobarId},
          {"foobar2", foobarId},
          {"football1", footballId},
          {"football2", footballId},
      });
  auto fooDirExtendedId = makeTestId("f00d1e");
  auto* fooDirExtendedTree = wrappedStore_->putTree(
      fooDirExtendedId,
      {
          {"foobar1", foobarId},
          {"foobar2", foobarId},
          {"foobar3", foobarId},
          {"football1", footballId},
          {"football2", footballId},
      });

  // Set up one commit with a root tree
  auto* commit1 = wrappedStore_->putCommit(RootId{"1"}, rootDirTree);
  // Set up a second commit with an additional file
  auto* commit2 = wrappedStore_->putCommit(RootId{"2"}, fooDirExtendedTree);

  // Fetch root tree for commit1, triggering its dependencies concurrently.
  auto fooDirRes = co_await
      [&]() -> folly::coro::movable_task<BackingStore::GetRootTreeResult> {
    auto getTask = folly::coro::co_invoke(
        [&]() -> folly::coro::movable_task<BackingStore::GetRootTreeResult> {
          co_return co_await filteredStore_->co_getRootTree(
              RootId{FilteredBackingStore::createFilteredRootId(
                  "1", kTestFilter2)},
              ObjectFetchContext::getNullContext());
        });
    auto triggerTask =
        folly::coro::co_invoke([&]() -> folly::coro::movable_task<void> {
          co_await folly::coro::co_reschedule_on_current_executor;
          commit1->trigger();
          co_await folly::coro::co_reschedule_on_current_executor;
          rootDirTree->trigger();
        });
    auto [r, _] = co_await folly::coro::collectAll(
        std::move(getTask), std::move(triggerTask));
    co_return std::move(r);
  }();

  // Get the object IDs of all the blobs from commit 1.
  auto [foobar1Name1, foobar1TreeEntry1] = *fooDirRes.tree->find("foobar1"_pc);
  auto foobar1OID1 = foobar1TreeEntry1.getObjectId();
  auto [foobar2Name1, foobar2TreeEntry1] = *fooDirRes.tree->find("foobar2"_pc);
  auto foobar2OID1 = foobar2TreeEntry1.getObjectId();
  auto [football1Name1, football1TreeEntry1] =
      *fooDirRes.tree->find("football1"_pc);
  auto football1OID1 = football1TreeEntry1.getObjectId();

  // We expect all the foo blobs in commit 1 to NOT be filtered. Therefore, foos
  // should equal foos. Football2 is filtered, and therefore unavailable for
  // comparison.
  EXPECT_EQ(
      filteredStore_->compareObjectsById(foobar1OID1, foobar2OID1),
      ObjectComparison::Identical);
  EXPECT_EQ(
      filteredStore_->compareObjectsById(foobar2OID1, foobar1OID1),
      ObjectComparison::Identical);
  EXPECT_EQ(
      filteredStore_->compareObjectsById(football1OID1, football1OID1),
      ObjectComparison::Identical);
  EXPECT_NE(
      filteredStore_->compareObjectsById(football1OID1, foobar1OID1),
      ObjectComparison::Identical);
  EXPECT_NE(
      filteredStore_->compareObjectsById(foobar2OID1, football1OID1),
      ObjectComparison::Identical);

  // Fetch root tree for commit2, triggering its dependencies concurrently.
  auto fooDirExtRes = co_await
      [&]() -> folly::coro::movable_task<BackingStore::GetRootTreeResult> {
    auto getTask = folly::coro::co_invoke(
        [&]() -> folly::coro::movable_task<BackingStore::GetRootTreeResult> {
          co_return co_await filteredStore_->co_getRootTree(
              RootId{FilteredBackingStore::createFilteredRootId(
                  "2", kTestFilter3)},
              ObjectFetchContext::getNullContext());
        });
    auto triggerTask =
        folly::coro::co_invoke([&]() -> folly::coro::movable_task<void> {
          co_await folly::coro::co_reschedule_on_current_executor;
          commit2->trigger();
          co_await folly::coro::co_reschedule_on_current_executor;
          fooDirExtendedTree->trigger();
        });
    auto [r, _] = co_await folly::coro::collectAll(
        std::move(getTask), std::move(triggerTask));
    co_return std::move(r);
  }();

  // Get the object IDs of all the blobs from commit 1.
  auto [foobar1Name2, foobar1TreeEntry2] =
      *fooDirExtRes.tree->find("foobar1"_pc);
  auto foobar1OID2 = foobar1TreeEntry2.getObjectId();
  auto [foobar2Name2, foobar2TreeEntry2] =
      *fooDirExtRes.tree->find("foobar2"_pc);
  auto foobar2OID2 = foobar2TreeEntry2.getObjectId();
  auto [football1Name2, football1TreeEntry2] =
      *fooDirExtRes.tree->find("football1"_pc);
  auto football1OID2 = football1TreeEntry2.getObjectId();
  auto [football2Name2, football2TreeEntry2] =
      *fooDirExtRes.tree->find("football2"_pc);
  auto football2OID2 = football2TreeEntry2.getObjectId();

  // Only football3 is unavailable for comparison in commit2. Let's make sure
  // all the corresponding blobs evaluate to equal even if they have different
  // filters.
  EXPECT_EQ(
      filteredStore_->compareObjectsById(foobar1OID1, foobar1OID2),
      ObjectComparison::Identical);
  EXPECT_EQ(
      filteredStore_->compareObjectsById(foobar2OID1, foobar1OID2),
      ObjectComparison::Identical);
  EXPECT_EQ(
      filteredStore_->compareObjectsById(football1OID1, football1OID2),
      ObjectComparison::Identical);
  EXPECT_EQ(
      filteredStore_->compareObjectsById(football1OID1, football2OID2),
      ObjectComparison::Identical);
  EXPECT_NE(
      filteredStore_->compareObjectsById(football1OID1, foobar1OID1),
      ObjectComparison::Identical);
  EXPECT_NE(
      filteredStore_->compareObjectsById(foobar2OID1, football2OID2),
      ObjectComparison::Identical);
}

CO_TEST_F(FakeSubstringFilteredBackingStoreTest, testCompareTreeObjectsById) {
  // Populate some blobs for testing.
  //
  // NOTE: FakeBackingStore is very dumb and implements its
  // compareObjectsById function as a bytewise comparison of ids. Therefore,
  // in order for two blobs to be equal, their ids (NOT their contents) need
  // to be equal.
  auto foobarId = makeTestId("f00");
  (void)wrappedStore_->putBlob(foobarId, "foobar");
  auto footballId = makeTestId("f001ba11");
  (void)wrappedStore_->putBlob(footballId, "football");
  auto bazbarId = makeTestId("ba5ba4");
  (void)wrappedStore_->putBlob(bazbarId, "bazbar");
  auto bazballId = makeTestId("ba5ba11");
  (void)wrappedStore_->putBlob(bazballId, "bazball");

  // populate some trees
  auto grandchildTreeId = makeTestId("ba5");
  auto grandchildTree = wrappedStore_->putTree(
      grandchildTreeId,
      {
          {"bazbar", bazbarId},
          {"bazball", bazballId},
      });
  auto childTreeId = makeTestId("f00ba5");
  auto childTree =
      wrappedStore_->putTree(childTreeId, {{"grandchild", grandchildTree}});
  auto modifiedChildTreeId = makeTestId("f00ba52");
  auto modifiedChildTree = wrappedStore_->putTree(
      modifiedChildTreeId,
      {{"grandchild", grandchildTree}, {"newentry", foobarId}});
  auto rootDirId = makeTestId("f00d");
  auto* rootDirTree = wrappedStore_->putTree(
      rootDirId,
      {
          {"foobar1", foobarId},
          {"foobar2", foobarId},
          {"football1", footballId},
          {"football2", footballId},
          {"child", childTree},
      });

  auto modifiedRootDirId = makeTestId("f00e");
  auto* modifiedRootDirTree = wrappedStore_->putTree(
      modifiedRootDirId,
      {
          {"foobar1", foobarId},
          {"foobar2", foobarId},
          {"football1", footballId},
          {"football2", footballId},
          {"child", modifiedChildTree},
      });

  // Set up one commit with a root tree
  auto* commit1 = wrappedStore_->putCommit(RootId{"1"}, rootDirTree);
  // Set up a second commit with an additional file
  auto* commit2 = wrappedStore_->putCommit(RootId{"2"}, modifiedRootDirTree);

  // Fetch both filter variants of commit1's root tree concurrently with a
  // single trigger pair (commit1, then rootDirTree) that fulfills both.
  auto [rootDirRes1, rootDirRes1V1] =
      co_await [&]() -> folly::coro::movable_task<std::pair<
                         BackingStore::GetRootTreeResult,
                         BackingStore::GetRootTreeResult>> {
    auto getTask1 = folly::coro::co_invoke(
        [&]() -> folly::coro::movable_task<BackingStore::GetRootTreeResult> {
          co_return co_await filteredStore_->co_getRootTree(
              RootId{FilteredBackingStore::createFilteredRootId(
                  "1", kTestFilter4Legacy)},
              ObjectFetchContext::getNullContext());
        });
    auto getTask1V1 = folly::coro::co_invoke(
        [&]() -> folly::coro::movable_task<BackingStore::GetRootTreeResult> {
          co_return co_await filteredStore_->co_getRootTree(
              RootId{FilteredBackingStore::createFilteredRootId(
                  "1", kTestFilter4V1)},
              ObjectFetchContext::getNullContext());
        });
    auto triggerTask =
        folly::coro::co_invoke([&]() -> folly::coro::movable_task<void> {
          co_await folly::coro::co_reschedule_on_current_executor;
          commit1->trigger();
          co_await folly::coro::co_reschedule_on_current_executor;
          rootDirTree->trigger();
        });
    auto [r1, r1V1, _] = co_await folly::coro::collectAll(
        std::move(getTask1), std::move(getTask1V1), std::move(triggerTask));
    co_return std::make_pair(std::move(r1), std::move(r1V1));
  }();

  // Get the object IDs of all the trees from commit 1.
  auto [childName, childEntry] = *rootDirRes1.tree->find("child"_pc);
  auto childOID = childEntry.getObjectId();
  auto childFuture1 =
      filteredStore_->getTree(childOID, ObjectFetchContext::getNullContext());
  childTree->trigger();
  auto childDirRes1 = std::move(childFuture1).get(0ms).tree;
  auto [grandchildName, grandchildEntry] = *childDirRes1->find("grandchild"_pc);
  auto grandchildOID = grandchildEntry.getObjectId();

  // Get the object IDs of all the trees from commit 1 (V1 filters).
  auto [childName1V1, childEntry1V1] = *rootDirRes1V1.tree->find("child"_pc);
  auto childOID1V1 = childEntry1V1.getObjectId();
  auto childFuture1V1 = filteredStore_->getTree(
      childOID1V1, ObjectFetchContext::getNullContext());
  childTree->trigger();
  auto childDirRes1V1 = std::move(childFuture1V1).get(0ms).tree;
  auto [grandchildName1V1, grandchildEntry1V1] =
      *childDirRes1V1->find("grandchild"_pc);
  auto grandchildOID1V1 = grandchildEntry1V1.getObjectId();

  // Fetch the root tree for commit2 concurrently with its triggers.
  auto rootDirCommit2Res = co_await
      [&]() -> folly::coro::movable_task<BackingStore::GetRootTreeResult> {
    auto getTask = folly::coro::co_invoke(
        [&]() -> folly::coro::movable_task<BackingStore::GetRootTreeResult> {
          co_return co_await filteredStore_->co_getRootTree(
              RootId{FilteredBackingStore::createFilteredRootId(
                  "2", kTestFilter5)},
              ObjectFetchContext::getNullContext());
        });
    auto triggerTask =
        folly::coro::co_invoke([&]() -> folly::coro::movable_task<void> {
          co_await folly::coro::co_reschedule_on_current_executor;
          commit2->trigger();
          co_await folly::coro::co_reschedule_on_current_executor;
          modifiedRootDirTree->trigger();
        });
    auto [r, _] = co_await folly::coro::collectAll(
        std::move(getTask), std::move(triggerTask));
    co_return std::move(r);
  }();

  // Get the object IDs of all the blobs from commit 2.
  auto [childName2, childEntry2] = *rootDirCommit2Res.tree->find("child"_pc);
  auto childOID2 = childEntry2.getObjectId();
  auto childFuture2 =
      filteredStore_->getTree(childOID2, ObjectFetchContext::getNullContext());
  modifiedChildTree->trigger();
  auto childDirRes2 = std::move(childFuture2).get(0ms).tree;
  auto [grandchildName2, grandchildEntry2] =
      *childDirRes2->find("grandchild"_pc);
  auto grandchildOID2 = grandchildEntry2.getObjectId();

  // The child tree should know it changed between filters (since the actual
  // contents changed), BUT FakeBackingStore is dumb and can't determine that.
  // Therefore, this just returns unknown.
  EXPECT_EQ(
      filteredStore_->compareObjectsById(childOID, childOID2),
      ObjectComparison::Unknown);
  // The root tree didn't change, but its children might have. So it reports
  // Unknown.
  EXPECT_EQ(
      filteredStore_->compareObjectsById(
          rootDirRes1.tree->getObjectId(),
          rootDirCommit2Res.tree->getObjectId()),
      ObjectComparison::Unknown);
  // The root tree should be identical to itself
  EXPECT_EQ(
      filteredStore_->compareObjectsById(
          rootDirRes1.tree->getObjectId(), rootDirRes1.tree->getObjectId()),
      ObjectComparison::Identical);
  // The grandchild tree got filtered, but it isn't aware that its children were
  // filtered. We return Unknown in this case.
  EXPECT_TRUE(
      filteredStore_->compareObjectsById(grandchildOID, grandchildOID2) ==
      ObjectComparison::Unknown);

  // These two trees have the same underlying tree (grandchildTreeId) and
  // bytewise different (but semantically identical) filters. They should
  // be Identical despite the bytewise filter difference.
  auto grandchildFIDLegacy = FilteredObjectId::fromObjectId(grandchildOID);
  auto grandchildFIDV1 = FilteredObjectId::fromObjectId(grandchildOID1V1);
  EXPECT_NE(grandchildFIDLegacy.filter(), grandchildFIDV1.filter());
  EXPECT_EQ(
      filteredStore_->compareObjectsById(grandchildOID, grandchildOID1V1),
      ObjectComparison::Identical);
}

TEST_F(FakePrefixFilteredBackingStoreTest, testCompareSimilarTreeObjectsById) {
  // The code that this test is testing only works when the
  // getFilterCoverageForPath check is immediately ready. See:
  // https://fburl.com/code/0xze5u4c
  //
  // Therefore this test will not work if we are running in debug mode because
  // we set detail::kImmediateFutureAlwaysDefer in debug mode.
  if (detail::kImmediateFutureAlwaysDefer) {
    return;
  }

  // These two trees have different filters, but the filters evaluate to the
  // same filtering results. These two trees are also different objects
  // altogether (i.e. they have different underlying ObjectIDs).
  //
  // These two trees should resolve to different objects, but a previous bug in
  // comparison logic caused them to evaluate as identical.
  auto substringFilter = std::make_unique<FakePrefixFilter>();
  auto treeFOID =
      FilteredObjectId{RelativePath{"bar"}, "foooo", makeTestId("0000")};
  auto treeFOIDFilter = treeFOID.filter();
  auto similarFilter = treeFOIDFilter.subpiece(0, treeFOIDFilter.size() - 2);
  // Ensure the two filters have the same coverage
  EXPECT_EQ(
      substringFilter->getFilterCoverageForPath(treeFOID.path(), similarFilter)
          .get(),
      substringFilter->getFilterCoverageForPath(treeFOID.path(), treeFOIDFilter)
          .get());
  // Ensure that the two objects are not identical
  auto similarObject = makeTestId("e1e10");
  EXPECT_NE(
      wrappedStore_->compareObjectsById(similarObject, treeFOID.object()),
      ObjectComparison::Identical);
  auto similarFOID = FilteredObjectId{
      treeFOID.path(),
      similarFilter,
      similarObject,
  };

  // We expect a tree with the same filter coverage but different underlying
  // objects to not be identical.
  EXPECT_NE(
      filteredStore_->compareObjectsById(treeFOID.oid(), similarFOID.oid()),
      ObjectComparison::Identical);
}

const auto kTestTimeout = 10s;

TEST_F(SaplingFilteredBackingStoreTest, testMercurialFFI) {
  // Set up one commit with a root tree
  auto filterRelPath = RelativePath{"filter"};
  auto rootDirRes = folly::coro::blockingWait(
      folly::coro::timeout(
          filteredStoreFFI_->co_getRootTree(
              RootId{FilteredBackingStore::createFilteredRootId(
                  commit1.value(),
                  fmt::format(
                      "{}:{}", filterRelPath.piece(), commit1.value()))},
              ObjectFetchContext::getNullContext()),
          kTestTimeout));

  // Get the object IDs of all the trees/files from the root dir.
  auto [dir2Name, dir2Entry] = *rootDirRes.tree->find("dir2"_pc);
  auto [srcName, srcEntry] = *rootDirRes.tree->find("src"_pc);
  auto fooTxtFindRes = rootDirRes.tree->find("foo.txt"_pc);
  auto barTxtFindRes = rootDirRes.tree->find("bar.txt"_pc);
  auto fooFindRes = rootDirRes.tree->find("foo"_pc);
  auto filteredOutFindRes = rootDirRes.tree->find("filtered_out"_pc);

  // Get all the files from the trees from commit 1.
  auto dir2Future = filteredStoreFFI_->getTree(
      dir2Entry.getObjectId(), ObjectFetchContext::getNullContext());
  auto dir2Res = std::move(dir2Future).get(kTestTimeout).tree;
  auto readmeFindRes = dir2Res->find("README"_pc);
  auto srcFuture = filteredStoreFFI_->getTree(
      srcEntry.getObjectId(), ObjectFetchContext::getNullContext());
  auto srcRes = std::move(srcFuture).get(kTestTimeout).tree;
  auto helloFindRes = srcRes->find("hello.txt"_pc);

  // We expect these files to be filtered
  EXPECT_EQ(fooFindRes, rootDirRes.tree->cend());
  EXPECT_EQ(readmeFindRes, dir2Res->cend());
  EXPECT_EQ(filteredOutFindRes, rootDirRes.tree->cend());

  // We expect these files to be present
  EXPECT_NE(fooTxtFindRes, rootDirRes.tree->cend());
  EXPECT_NE(barTxtFindRes, rootDirRes.tree->cend());
  EXPECT_NE(helloFindRes, srcRes->cend());
}

TEST_F(SaplingFilteredBackingStoreTest, testMercurialFFINullFilter) {
  // Set up one commit with a root tree
  auto rootDirRes = folly::coro::blockingWait(
      folly::coro::timeout(
          filteredStoreFFI_->co_getRootTree(
              RootId{FilteredBackingStore::createFilteredRootId(
                  commit1.value(), "null")},
              ObjectFetchContext::getNullContext()),
          kTestTimeout));

  // Get the object IDs of all the trees/files from the root dir.
  auto [dir2Name, dir2Entry] = *rootDirRes.tree->find("dir2"_pc);
  auto [srcName, srcEntry] = *rootDirRes.tree->find("src"_pc);
  auto fooTxtFindRes = rootDirRes.tree->find("foo.txt"_pc);
  auto barTxtFindRes = rootDirRes.tree->find("bar.txt"_pc);
  auto fooFindRes = rootDirRes.tree->find("foo"_pc);
  auto filteredOutFindRes = rootDirRes.tree->find("filtered_out"_pc);

  // Get all the files from the trees from commit 1.
  auto dir2Future = filteredStoreFFI_->getTree(
      dir2Entry.getObjectId(), ObjectFetchContext::getNullContext());
  auto dir2Res = std::move(dir2Future).get(kTestTimeout).tree;
  auto readmeFindRes = dir2Res->find("README"_pc);
  auto srcFuture = filteredStoreFFI_->getTree(
      srcEntry.getObjectId(), ObjectFetchContext::getNullContext());
  auto srcRes = std::move(srcFuture).get(kTestTimeout).tree;
  auto helloFindRes = srcRes->find("hello.txt"_pc);

  // We expect all files to be present
  EXPECT_NE(fooFindRes, rootDirRes.tree->cend());
  EXPECT_NE(readmeFindRes, dir2Res->cend());
  EXPECT_NE(filteredOutFindRes, rootDirRes.tree->cend());
  EXPECT_NE(fooTxtFindRes, rootDirRes.tree->cend());
  EXPECT_NE(barTxtFindRes, rootDirRes.tree->cend());
  EXPECT_NE(helloFindRes, srcRes->cend());
}

TEST_F(SaplingFilteredBackingStoreTest, walkDetectorAcceptsRawAndFilteredIds) {
  // Under the null filter the root's directories are recursively unfiltered,
  // so the entries of their trees keep their raw sapling ids while the root's
  // own entries carry filtered ids.
  auto rootDirRes = folly::coro::blockingWait(
      folly::coro::timeout(
          filteredStoreFFI_->co_getRootTree(
              RootId{FilteredBackingStore::createFilteredRootId(
                  commit1.value(), "null")},
              ObjectFetchContext::getNullContext()),
          kTestTimeout));
  auto srcId = rootDirRes.tree->find("src"_pc)->second.getObjectId();
  auto fooTxtId = rootDirRes.tree->find("foo.txt"_pc)->second.getObjectId();
  auto srcTree =
      filteredStoreFFI_->getTree(srcId, ObjectFetchContext::getNullContext())
          .get(kTestTimeout)
          .tree;
  auto helloId = srcTree->find("hello.txt"_pc)->second.getObjectId();
  ASSERT_TRUE(SlOid::hasValidType(helloId));
  ASSERT_FALSE(SlOid::hasValidType(fooTxtId));

  auto detector = filteredStoreFFI_->createWalkDetector(testPath + "mount"_pc);
  ASSERT_NE(detector, nullptr);
  EXPECT_NO_THROW(detector->witnessFileRead(
      helloId,
      ObjectFetchContext::FromNetworkFetch,
      OptionalProcessId{},
      std::nullopt));
  EXPECT_NO_THROW(detector->witnessFileRead(
      fooTxtId,
      ObjectFetchContext::FromNetworkFetch,
      OptionalProcessId{},
      std::nullopt));
  EXPECT_NO_THROW(detector->witnessTreeRead(
      srcId,
      *srcTree,
      ObjectFetchContext::FromNetworkFetch,
      OptionalProcessId{}));
}

TEST_F(SaplingFilteredBackingStoreTest, testMercurialFFIInvalidFOID) {
  // Set up one commit with a root tree
  auto filterRelPath = RelativePath{"filter"};
  auto rootDirRes = folly::coro::blockingWait(
      folly::coro::timeout(
          filteredStoreFFI_->co_getRootTree(
              RootId{FilteredBackingStore::createFilteredRootId(
                  commit1.value(),
                  fmt::format(
                      "{}:{}", filterRelPath.piece(), commit1.value()))},
              ObjectFetchContext::getNullContext()),
          kTestTimeout));

  // Get the object IDs of all the trees/files from the root dir.
  auto [dir2Name, dir2Entry] = *rootDirRes.tree->find("dir2"_pc);
  auto [srcName, srcEntry] = *rootDirRes.tree->find("src"_pc);
  auto fooTxtFindRes = rootDirRes.tree->find("foo.txt"_pc);
  auto barTxtFindRes = rootDirRes.tree->find("bar.txt"_pc);
  auto fooFindRes = rootDirRes.tree->find("foo"_pc);
  auto filteredOutFindRes = rootDirRes.tree->find("filtered_out"_pc);

  // Passing underlying ObjectId works due to unfiltered tree fast path
  // (D82507321). In practice, nothing should reference a should-be-filtered
  // tree id.
  auto dir2OID =
      FilteredObjectId::fromObjectId(dir2Entry.getObjectId()).object();
  EXPECT_NO_THROW(filteredStoreFFI_->getTree(
      dir2OID, ObjectFetchContext::getNullContext()));

  auto src2OID =
      FilteredObjectId::fromObjectId(srcEntry.getObjectId()).object();
  EXPECT_NO_THROW(filteredStoreFFI_->getTree(
      src2OID, ObjectFetchContext::getNullContext()));

  // We still expect foo and filtered_out to be filtered.
  EXPECT_EQ(fooFindRes, rootDirRes.tree->cend());
  EXPECT_EQ(filteredOutFindRes, rootDirRes.tree->cend());

  // We expect these files to be present
  EXPECT_NE(fooTxtFindRes, rootDirRes.tree->cend());
  EXPECT_NE(barTxtFindRes, rootDirRes.tree->cend());
}

TEST_F(FakeSubstringFilteredBackingStoreTest, testCompareRootsById) {
  // Create RootIds with different filter IDs but same underlying root
  auto underlyingRoot = std::string("1234567890abcdef1234567890abcdef12345678");
  auto differentUnderlyingRoot =
      std::string("fedcba0987654321fedcba0987654321fedcba09");
  auto filterId1V1 = std::string("V1:filter1");
  auto filterId1V2 = std::string("V2:filter1");
  auto filterId2 = std::string("V1:filter2");

  auto rootId1V1 = RootId{
      FilteredBackingStore::createFilteredRootId(underlyingRoot, filterId1V1)};
  auto rootId1V2 = RootId{
      FilteredBackingStore::createFilteredRootId(underlyingRoot, filterId1V2)};
  auto rootId2 = RootId{
      FilteredBackingStore::createFilteredRootId(underlyingRoot, filterId2)};
  auto rootId3 = RootId{FilteredBackingStore::createFilteredRootId(
      differentUnderlyingRoot, filterId1V1)};

  // Same RootId should be identical
  EXPECT_EQ(
      filteredStore_->compareRootsById(rootId1V1, rootId1V1),
      ObjectComparison::Identical);

  // Same underlying root but different filter should be different
  EXPECT_EQ(
      filteredStore_->compareRootsById(rootId1V1, rootId2),
      ObjectComparison::Different);

  // Same underlying root and bytewise different filter (but same are
  // areFiltersIdentical result) should be identical
  EXPECT_EQ(
      filteredStore_->compareRootsById(rootId1V1, rootId1V2),
      ObjectComparison::Identical);

  // FIXME: Different underlying root should be different
  EXPECT_EQ(
      filteredStore_->compareRootsById(rootId1V1, rootId3),
      ObjectComparison::Different);
}

TEST_F(FakeSubstringFilteredBackingStoreTest, parseObjectIdRenderedTree) {
  auto foid =
      FilteredObjectId{RelativePath{"a/b"}, "V1:foo", makeTestId("0000")};
  auto rendered = filteredStore_->renderObjectId(foid.oid());
  EXPECT_EQ(foid.oid(), filteredStore_->parseObjectId(rendered));
}

TEST_F(FakeSubstringFilteredBackingStoreTest, parseObjectIdMalformedTree) {
  EXPECT_THROW(filteredStore_->parseObjectId("17:abc"), std::invalid_argument);
  EXPECT_THROW(filteredStore_->parseObjectId("17:"), std::invalid_argument);
  EXPECT_THROW(filteredStore_->parseObjectId("17:3:ab"), std::invalid_argument);
  EXPECT_THROW(
      filteredStore_->parseObjectId("17:3:foo5:ab"), std::invalid_argument);
}

TEST_F(FakeSubstringFilteredBackingStoreTest, parseObjectIdLengthNearMax) {
  // Adding a length this close to SIZE_MAX to an index wraps the end index
  // back into the string, so an end-index bounds check alone accepts these.
  auto huge = fmt::format("{}", std::numeric_limits<size_t>::max() - 2);
  auto tail = std::string(13, 'p') + std::string(40, 'a');
  EXPECT_THROW(
      filteredStore_->parseObjectId(fmt::format("17:{}:{}", huge, tail)),
      std::invalid_argument);
  EXPECT_THROW(
      filteredStore_->parseObjectId(fmt::format("17:3:foo{}:{}", huge, tail)),
      std::invalid_argument);
}

TEST_F(FakeSubstringFilteredBackingStoreTest, parseObjectIdRawHex) {
  // A raw 40-char hex string without a colon should be delegated to the
  // underlying backing store instead of throwing.
  auto rawHex = "a8767dadf91caaaabfb7c95597df28f77f13516e";
  auto result = filteredStore_->parseObjectId(rawHex);
  EXPECT_EQ(rawHex, result.asString());
}

TEST_F(FakeSubstringFilteredBackingStoreTest, parseObjectIdHashColonPath) {
  // A SaplingBackingStore rendered ID in "hash:path" format has the colon at
  // position 40, which is too far to be a FilteredObjectId type prefix.
  // It should be delegated to the underlying backing store.
  auto hashColonPath =
      "f22e7e2b0624e5d287f24bab7021f1af5e71fc73:fbcode/eden/fs/service/Foo.h";
  auto result = filteredStore_->parseObjectId(hashColonPath);
  EXPECT_EQ(hashColonPath, result.asString());
}

TEST_F(FakeSubstringFilteredBackingStoreTest, parseObjectIdFilteredFormat) {
  auto rawHex = "a8767dadf91caaaabfb7c95597df28f77f13516e";
  auto filteredStr = std::string("16:") + rawHex;
  auto result = filteredStore_->parseObjectId(filteredStr);
  auto foid = FilteredObjectId::fromObjectId(result);
  EXPECT_EQ(FilteredObjectIdType::OBJECT_TYPE_BLOB, foid.objectType());
}

TEST_F(
    FakeSubstringFilteredBackingStoreTest,
    restrictedTreePreservedAfterFiltering) {
  auto [file, file_id] = wrappedStore_->putBlob("content");

  // Test 1: Non-restricted tree preserves isRestricted=false
  auto normalRootId = makeTestId("1001");
  auto* normalRootDir = wrappedStore_->putTree(
      normalRootId,
      {
          {"normal_dir", wrappedStore_->putTree({{"a.txt", file_id}})},
          {"another_dir", wrappedStore_->putTree({{"b.txt", file_id}})},
      });
  EXPECT_FALSE(normalRootDir->get().isRestricted());

  auto normalTreeId =
      FilteredObjectId(RelativePath{""}, kTestFilter1, normalRootId);
  const auto& normalTreeOID = normalTreeId.oid();
  auto normalFuture = filteredStore_->getTree(
      normalTreeOID, ObjectFetchContext::getNullContext());
  normalRootDir->trigger();
  auto normalTree = std::move(normalFuture).get(0ms).tree;
  EXPECT_FALSE(normalTree->isRestricted());
  EXPECT_NE(normalTree->find("normal_dir"_pc), normalTree->cend());

  // Test 2: Restricted tree preserves isRestricted=true
  auto restrictedRootId = makeTestId("2002");
  auto* restrictedRootDir = wrappedStore_->putRestrictedTree(
      restrictedRootId,
      {
          {"secret_dir", wrappedStore_->putTree({{"s.txt", file_id}})},
      });
  EXPECT_TRUE(restrictedRootDir->get().isRestricted());

  auto restrictedTreeId =
      FilteredObjectId(RelativePath{""}, kTestFilter1, restrictedRootId);
  const auto& restrictedTreeOID = restrictedTreeId.oid();
  auto restrictedFuture = filteredStore_->getTree(
      restrictedTreeOID, ObjectFetchContext::getNullContext());
  restrictedRootDir->trigger();
  auto restrictedTree = std::move(restrictedFuture).get(0ms).tree;
  EXPECT_TRUE(restrictedTree->isRestricted());
}

} // namespace facebook::eden
