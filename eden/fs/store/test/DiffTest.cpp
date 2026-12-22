/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#include "eden/fs/store/Diff.h"

#include <folly/coro/Invoke.h>
#include <folly/coro/Task.h>
#include <folly/executors/ManualExecutor.h>
#include <folly/testing/TestUtils.h>
#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "eden/common/utils/ImmediateFuture.h"
#include "eden/common/utils/PathFuncs.h"
#include "eden/common/utils/ProcessInfoCache.h"
#include "eden/fs/config/EdenConfig.h"
#include "eden/fs/config/ReloadableConfig.h"
#include "eden/fs/model/git/TopLevelIgnores.h"
#include "eden/fs/store/DiffContext.h"
#include "eden/fs/store/ObjectStore.h"
#include "eden/fs/store/ScmStatusDiffCallback.h"
#include "eden/fs/store/TreeCache.h"
#include "eden/fs/telemetry/EdenFsEventsLogger.h"
#include "eden/fs/telemetry/EdenStats.h"
#include "eden/fs/testharness/FakeBackingStore.h"
#include "eden/fs/testharness/FakeTreeBuilder.h"
#include "eden/fs/testharness/TestUtil.h"
#include "eden/fs/utils/RootPathMatcher.h"

using namespace facebook::eden;
using namespace std::chrono_literals;
using folly::StringPiece;
using std::make_shared;
using ::testing::Pair;
using ::testing::UnorderedElementsAre;

namespace facebook::eden {

inline void PrintTo(ScmFileStatus status, ::std::ostream* os) {
  switch (status) {
    case ScmFileStatus::ADDED:
      *os << "ADDED";
      return;
    case ScmFileStatus::MODIFIED:
      *os << "MODIFIED";
      return;
    case ScmFileStatus::REMOVED:
      *os << "REMOVED";
      return;
    case ScmFileStatus::IGNORED:
      *os << "IGNORED";
      return;
  }
  *os << "unknown status " << static_cast<unsigned int>(status);
}

constexpr size_t kTreeCacheMaximumSize = 1000; // bytes
constexpr size_t kTreeCacheMinimumEntries = 0;

} // namespace facebook::eden

class DiffTest : public ::testing::Test {
 protected:
  void SetUp() override {
    std::shared_ptr<EdenConfig> rawEdenConfig{
        EdenConfig::createTestEdenConfig()};
    rawEdenConfig->inMemoryTreeCacheSize.setValue(
        kTreeCacheMaximumSize, ConfigSourceType::Default, true);
    rawEdenConfig->inMemoryTreeCacheMinimumItems.setValue(
        kTreeCacheMinimumEntries, ConfigSourceType::Default, true);
    auto edenConfig = std::make_shared<ReloadableConfig>(rawEdenConfig);
    auto treeCache = TreeCache::create(edenConfig, makeRefPtr<EdenStats>());
    backingStore_ = make_shared<FakeBackingStore>();
    store_ = ObjectStore::create(
        backingStore_,
        treeCache,
        makeRefPtr<EdenStats>(),
        std::make_shared<ProcessInfoCache>(),
        std::make_shared<EdenFsEventsLogger>(nullptr),
        edenConfig,
        kPathMapDefaultCaseSensitive,
        folly::getKeepAliveToken(&executor_));
  }

  std::unique_ptr<DiffContext> makeDiffContext(
      DiffCallback* callback,
      std::unique_ptr<TopLevelIgnores> topLevelIgnores,
      bool listIgnored = true,
      CaseSensitivity caseSensitive = kPathMapDefaultCaseSensitive) {
    return std::make_unique<DiffContext>(
        callback,
        folly::CancellationToken{},
        ObjectFetchContext::getNullContext(),
        listIgnored,
        caseSensitive,
        store_,
        std::move(topLevelIgnores));
  }

  ScmStatus diffFiltered(
      const RootId& from,
      const RootId& to,
      const RootPathMatcher& filter,
      std::vector<std::string> include = {},
      std::vector<std::string> exclude = {}) {
    ScmStatusDiffCallback callback;
    auto context = makeDiffContext(&callback, nullptr);
    context->includedSuffixes = std::move(include);
    context->excludedSuffixes = std::move(exclude);
    auto task = folly::coro::co_invoke([&]() -> folly::coro::Task<void> {
      co_await co_diffRoots(context.get(), from, to, filter.lookup({}));
    });
    folly::coro::co_withExecutor(&executor_, std::move(task))
        .start()
        .via(&executor_)
        .getVia(&executor_);
    return callback.extractStatus();
  }

  ImmediateFuture<ScmStatus> diffCommitsFuture(
      ObjectId id1,
      ObjectId id2,
      std::string userIgnoreContents = {},
      std::string systemIgnoreContents = {},
      bool listIgnored = true,
      CaseSensitivity caseSensitive = kPathMapDefaultCaseSensitive) {
    auto callback = std::make_unique<ScmStatusDiffCallback>();
    auto topLevelIgnores = std::make_unique<TopLevelIgnores>(
        std::move(userIgnoreContents), std::move(systemIgnoreContents));
    auto diffContext = makeDiffContext(
        callback.get(), std::move(topLevelIgnores), listIgnored, caseSensitive);

    auto fut = diffTrees(diffContext.get(), RelativePathPiece{}, id1, id2);
    return std::move(fut)
        .thenValue([callback = std::move(callback)](auto&&) {
          return callback->extractStatus();
        })
        .ensure([context = std::move(diffContext)] {});
  }

  ImmediateFuture<ScmStatus> diffCommits(
      folly::StringPiece commit1,
      folly::StringPiece commit2) {
    return makeImmediateFutureWith([&]() {
      auto tree1Future = store_->getRootTree(
          RootId{commit1.str()}, ObjectFetchContext::getNullContext());
      auto tree2Future = store_->getRootTree(
          RootId{commit2.str()}, ObjectFetchContext::getNullContext());

      return collectAllSafe(std::move(tree1Future), std::move(tree2Future))
          .thenValue([this](
                         std::tuple<
                             ObjectStore::GetRootTreeResult,
                             ObjectStore::GetRootTreeResult>&& tup) {
            const auto& [tree1, tree2] = tup;
            return diffCommitsFuture(tree1.treeId, tree2.treeId);
          });
    });
  }

  ScmStatus diffCommitsWithGitIgnore(
      ObjectId id1,
      ObjectId id2,
      std::string userIgnoreContents = {},
      std::string systemIgnoreContents = {},
      bool listIgnored = true,
      CaseSensitivity caseSensitive = kPathMapDefaultCaseSensitive) {
    return getVia(diffCommitsFuture(
        std::move(id1),
        std::move(id2),
        std::move(userIgnoreContents),
        std::move(systemIgnoreContents),
        listIgnored,
        caseSensitive));
  }

  // Fetches that suspend on the fake backing store resume on executor_, so
  // waiting for a result has to drive it.
  template <typename T>
  T getVia(ImmediateFuture<T> future) {
    return std::move(future).semi().via(&executor_).getVia(&executor_);
  }

  // Declared before store_, which holds a KeepAlive on it: a ManualExecutor
  // waits in its destructor until every KeepAlive is released.
  folly::ManualExecutor executor_;
  std::shared_ptr<FakeBackingStore> backingStore_;
  std::shared_ptr<ObjectStore> store_;
};

TEST_F(DiffTest, unknownCommit) {
  auto future = diffCommits("1", "1");
  EXPECT_THROW_RE(
      getVia(std::move(future)), std::domain_error, "commit .* not found");
}

TEST_F(DiffTest, sameCommit) {
  FakeTreeBuilder builder;

  builder.setFile("a/b/c/d/e/f.txt", "contents");
  builder.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("1", builder)->setReady();

  auto result = getVia(diffCommits("1", "1"));
  EXPECT_THAT(*result.errors(), UnorderedElementsAre());
  EXPECT_THAT(*result.entries(), UnorderedElementsAre());
}

TEST_F(DiffTest, basicDiff) {
  FakeTreeBuilder builder;

  builder.setFile("a/b/c/d/e/f.txt", "contents");
  builder.setFile("a/b/1.txt", "1");
  builder.setFile("a/b/2.txt", "2");
  builder.setFile("a/b/3.txt", "3");
  builder.setFile("src/main.c", "hello world");
  builder.setFile("src/lib.c", "helper code");
  builder.setFile("src/test/test.c", "testing");
  builder.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("1", builder)->setReady();

  // Modify one file, add one file, and remove one file
  auto builder2 = builder.clone();
  builder2.replaceFile("src/main.c", "hello world v2");
  builder2.setFile("src/test/test2.c", "another test");
  builder2.removeFile("a/b/1.txt");
  builder2.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("2", builder2)->setReady();

  auto result = getVia(diffCommits("1", "2"));
  EXPECT_THAT(*result.errors(), UnorderedElementsAre());
  EXPECT_THAT(
      *result.entries(),
      UnorderedElementsAre(
          Pair("src/main.c", ScmFileStatus::MODIFIED),
          Pair("src/test/test2.c", ScmFileStatus::ADDED),
          Pair("a/b/1.txt", ScmFileStatus::REMOVED)));
}

TEST_F(DiffTest, directoryOrdering) {
  FakeTreeBuilder builder;

  // Test adding and removing files at the beginning and end of the sorted
  // directory list.  This exercises different code paths in the diff logic.
  builder.setFile("src/foo/bbb.txt", "b");
  builder.setFile("src/foo/ccc.txt", "c");
  builder.setFile("src/foo/xxx.txt", "x");
  builder.setFile("src/foo/yyy.txt", "y");
  builder.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("1", builder)->setReady();

  auto builder2 = builder.clone();
  builder2.setFile("src/foo/aaa.txt", "a");
  builder2.setFile("src/foo/zzz.txt", "z");
  builder2.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("2", builder2)->setReady();

  auto result = getVia(diffCommits("1", "2"));
  EXPECT_THAT(*result.errors(), UnorderedElementsAre());
  EXPECT_THAT(
      *result.entries(),
      UnorderedElementsAre(
          Pair("src/foo/aaa.txt", ScmFileStatus::ADDED),
          Pair("src/foo/zzz.txt", ScmFileStatus::ADDED)));

  auto result2 = getVia(diffCommits("2", "1"));
  EXPECT_THAT(*result2.errors(), UnorderedElementsAre());
  EXPECT_THAT(
      *result2.entries(),
      UnorderedElementsAre(
          Pair("src/foo/aaa.txt", ScmFileStatus::REMOVED),
          Pair("src/foo/zzz.txt", ScmFileStatus::REMOVED)));
}

#ifndef _WIN32
// Not running this test on Windows because of the broken symlink support
TEST_F(DiffTest, modeChange) {
  FakeTreeBuilder builder;

  builder.setFile("some_file", "contents");
  builder.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("1", builder)->setReady();

  // Modify one file, add one file, and remove one file
  auto builder2 = builder.clone();
  builder2.replaceSymlink("some_file", "contents");
  builder2.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("2", builder2)->setReady();

  auto result = getVia(diffCommits("1", "2"));
  EXPECT_THAT(*result.errors(), UnorderedElementsAre());
  EXPECT_THAT(
      *result.entries(),
      UnorderedElementsAre(Pair("some_file", ScmFileStatus::MODIFIED)));

  auto result2 = getVia(diffCommits("2", "1"));
  EXPECT_THAT(*result2.errors(), UnorderedElementsAre());
  EXPECT_THAT(
      *result2.entries(),
      UnorderedElementsAre(Pair("some_file", ScmFileStatus::MODIFIED)));
}
#endif // !_WIN32

TEST_F(DiffTest, newDirectory) {
  FakeTreeBuilder builder;

  builder.setFile("src/foo/a.txt", "a");
  builder.setFile("src/foo/b.txt", "b");
  builder.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("1", builder)->setReady();

  auto builder2 = builder.clone();
  builder2.setFile("src/foo/a/b/c.txt", "c");
  builder2.setFile("src/foo/a/b/d.txt", "d");
  builder2.setFile("src/foo/a/b/e.txt", "e");
  builder2.setFile("src/foo/a/b/f/g.txt", "g");
  builder2.setFile("src/foo/z/y/x.txt", "x");
  builder2.setFile("src/foo/z/y/w.txt", "w");
  builder2.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("2", builder2)->setReady();

  auto result = getVia(diffCommits("1", "2"));
  EXPECT_THAT(*result.errors(), UnorderedElementsAre());
  EXPECT_THAT(
      *result.entries(),
      UnorderedElementsAre(
          Pair("src/foo/a/b/c.txt", ScmFileStatus::ADDED),
          Pair("src/foo/a/b/d.txt", ScmFileStatus::ADDED),
          Pair("src/foo/a/b/e.txt", ScmFileStatus::ADDED),
          Pair("src/foo/a/b/f/g.txt", ScmFileStatus::ADDED),
          Pair("src/foo/z/y/x.txt", ScmFileStatus::ADDED),
          Pair("src/foo/z/y/w.txt", ScmFileStatus::ADDED)));

  auto result2 = getVia(diffCommits("2", "1"));
  EXPECT_THAT(*result2.errors(), UnorderedElementsAre());
  EXPECT_THAT(
      *result2.entries(),
      UnorderedElementsAre(
          Pair("src/foo/a/b/c.txt", ScmFileStatus::REMOVED),
          Pair("src/foo/a/b/d.txt", ScmFileStatus::REMOVED),
          Pair("src/foo/a/b/e.txt", ScmFileStatus::REMOVED),
          Pair("src/foo/a/b/f/g.txt", ScmFileStatus::REMOVED),
          Pair("src/foo/z/y/x.txt", ScmFileStatus::REMOVED),
          Pair("src/foo/z/y/w.txt", ScmFileStatus::REMOVED)));
}

TEST_F(DiffTest, fileToDirectory) {
  FakeTreeBuilder builder;

  builder.setFile("src/foo/a.txt", "a");
  builder.setFile("src/foo/b.txt", "b", /* executable */ true);
  builder.setFile("src/foo/a", "regular file");
  builder.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("1", builder)->setReady();

  auto builder2 = builder.clone();
  builder2.removeFile("src/foo/a");
  builder2.setFile("src/foo/a/b/c.txt", "c");
  builder2.setFile("src/foo/a/b/d.txt", "d");
  builder2.setFile("src/foo/a/b/e.txt", "e");
  builder2.setFile("src/foo/a/b/f/g.txt", "g");
  builder2.setFile("src/foo/z/y/x.txt", "x");
  builder2.setFile("src/foo/z/y/w.txt", "w");
  builder2.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("2", builder2)->setReady();

  auto result = getVia(diffCommits("1", "2"));
  EXPECT_THAT(*result.errors(), UnorderedElementsAre());
  EXPECT_THAT(
      *result.entries(),
      UnorderedElementsAre(
          Pair("src/foo/a", ScmFileStatus::REMOVED),
          Pair("src/foo/a/b/c.txt", ScmFileStatus::ADDED),
          Pair("src/foo/a/b/d.txt", ScmFileStatus::ADDED),
          Pair("src/foo/a/b/e.txt", ScmFileStatus::ADDED),
          Pair("src/foo/a/b/f/g.txt", ScmFileStatus::ADDED),
          Pair("src/foo/z/y/x.txt", ScmFileStatus::ADDED),
          Pair("src/foo/z/y/w.txt", ScmFileStatus::ADDED)));

  auto result2 = getVia(diffCommits("2", "1"));
  EXPECT_THAT(*result2.errors(), UnorderedElementsAre());
  EXPECT_THAT(
      *result2.entries(),
      UnorderedElementsAre(
          Pair("src/foo/a", ScmFileStatus::ADDED),
          Pair("src/foo/a/b/c.txt", ScmFileStatus::REMOVED),
          Pair("src/foo/a/b/d.txt", ScmFileStatus::REMOVED),
          Pair("src/foo/a/b/e.txt", ScmFileStatus::REMOVED),
          Pair("src/foo/a/b/f/g.txt", ScmFileStatus::REMOVED),
          Pair("src/foo/z/y/x.txt", ScmFileStatus::REMOVED),
          Pair("src/foo/z/y/w.txt", ScmFileStatus::REMOVED)));
}

TEST_F(DiffTest, blockedFutures) {
  FakeTreeBuilder builder;

  // Build the commits, but do not make the data ready yet in the
  // FakeBackingStore, so that Futures needing this data will not complete
  // immediately.

  // Create data for the first commit
  builder.setFile("a/b/c/d/e/f.txt", "contents");
  builder.setFile("a/b/1.txt", "1");
  builder.setFile("a/b/2.txt", "2");
  builder.setFile("a/b/3.txt", "3");
  builder.setFile("src/main.c", "hello world");
  builder.setFile("src/lib.c", "helper code");
  builder.setFile("src/test/test.c", "testing");
  builder.finalize(backingStore_, /* setReady */ false);
  auto root1 = backingStore_->putCommit("1", builder);

  // Create data for the second commit
  auto builder2 = builder.clone();
  builder2.replaceFile("src/main.c", "hello world v2");
  builder2.setFile("src/test/test2.c", "another test");
  builder2.removeFile("a/b/c/d/e/f.txt");
  builder2.replaceFile("a/b/1.txt", "1", /* executable */ true);
  builder2.setFile("src/newdir/a.txt", "a");
  builder2.setFile("src/newdir/b/c.txt", "c");
  builder2.setFile("src/newdir/b/d.txt", "d");
  builder2.finalize(backingStore_, /* setReady */ false);
  auto root2 = backingStore_->putCommit("2", builder2);

  auto& executor = executor_;
  auto resultFuture = diffCommits("1", "2").semi().via(&executor);
  executor.drain();
  EXPECT_FALSE(resultFuture.isReady());

  // Now gradually mark the data in each commit ready, so the diff
  // will make progress as we mark more things ready.

  // Make the root commit & tree for commit 1
  root1->setReady();
  builder.setReady("");
  executor.drain();
  EXPECT_FALSE(resultFuture.isReady());

  // Mark everything under src/ ready in both trees
  builder.setAllReadyUnderTree("src");
  builder2.setAllReadyUnderTree("src");
  executor.drain();
  EXPECT_FALSE(resultFuture.isReady());

  // Mark the root commit and tree ready for commit 2.
  root2->setReady();
  builder2.setReady("");
  executor.drain();
  EXPECT_FALSE(resultFuture.isReady());

  // Mark the hierarchy under "a" ready.
  // Note that we don't have to mark blobs ready, the diffing code
  // only needs to get the tree data.
  builder.setReady("a");
  builder2.setReady("a");
  executor.drain();
  EXPECT_FALSE(resultFuture.isReady());
  builder.setReady("a/b");
  builder2.setReady("a/b");
  executor.drain();
  EXPECT_FALSE(resultFuture.isReady());
  builder.setReady("a/b/c");
  executor.drain();
  EXPECT_FALSE(resultFuture.isReady());
  builder.setReady("a/b/c/d");
  executor.drain();
  EXPECT_FALSE(resultFuture.isReady());
  // a/b/c/d/e is the last directory that remains not ready yet.
  // Even though we mark it as ready, we still need the files themselves to be
  // ready since we compare blobs in the diff operation
  builder.setReady("a/b/c/d/e");
  executor.drain();
  EXPECT_TRUE(resultFuture.isReady());

  auto result = std::move(resultFuture).get(0ms);
  EXPECT_THAT(*result.errors(), UnorderedElementsAre());

  // TODO: T66590035
#ifndef _WIN32
  EXPECT_THAT(
      *result.entries(),
      UnorderedElementsAre(
          Pair("src/main.c", ScmFileStatus::MODIFIED),
          Pair("src/test/test2.c", ScmFileStatus::ADDED),
          Pair("a/b/c/d/e/f.txt", ScmFileStatus::REMOVED),
          Pair("a/b/1.txt", ScmFileStatus::MODIFIED),
          Pair("src/newdir/a.txt", ScmFileStatus::ADDED),
          Pair("src/newdir/b/c.txt", ScmFileStatus::ADDED),
          Pair("src/newdir/b/d.txt", ScmFileStatus::ADDED)));
#endif
}

TEST_F(DiffTest, loadTreeError) {
  FakeTreeBuilder builder;

  // Create data for the first commit
  builder.setFile("a/b/1.txt", "1");
  builder.setFile("a/b/2.txt", "2");
  builder.setFile("a/b/3.txt", "3");
  builder.setFile("x/y/test.txt", "test");
  builder.setFile("x/y/z/file1.txt", "file1");
  builder.finalize(backingStore_, /* setReady */ false);
  auto root1 = backingStore_->putCommit("1", builder);

  // Create data for the second commit
  auto builder2 = builder.clone();
  builder2.replaceFile("a/b/3.txt", "new3");
  builder2.setFile("x/y/z/file2.txt", "file2");
  builder2.finalize(backingStore_, /* setReady */ false);
  auto root2 = backingStore_->putCommit("2", builder2);

  auto& executor = executor_;

  auto resultFuture = diffCommits("1", "2").semi().via(&executor);
  executor.drain();
  EXPECT_FALSE(resultFuture.isReady());

  // Make the root commit & tree for commit 1
  root1->setReady();
  builder.setReady("");
  root2->setReady();
  builder2.setReady("");
  executor.drain();
  EXPECT_FALSE(resultFuture.isReady());

  builder.setReady("x");
  builder.setReady("x/y");
  builder.setReady("x/y/z");

  builder2.setReady("x");
  builder2.setReady("x/y");
  // A drain is required here to ensure that the x/y/z StoredObject is waited
  // on when triggerError is called on it.
  executor.drain();
  // Report an error loading x/y/z on commit2
  builder2.triggerError("x/y/z", std::runtime_error("oh noes"));
  executor.drain();
  EXPECT_FALSE(resultFuture.isReady());

  builder.setAllReadyUnderTree("a");
  builder2.setAllReadyUnderTree("a");
  executor.drain();
  EXPECT_TRUE(resultFuture.isReady());

  auto result = std::move(resultFuture).get(0ms);
  EXPECT_THAT(
      *result.errors(),
      UnorderedElementsAre(Pair(
          "x/y/z",
          folly::exceptionStr(std::runtime_error("oh noes")).c_str())));
  EXPECT_THAT(
      *result.entries(),
      UnorderedElementsAre(Pair("a/b/3.txt", ScmFileStatus::MODIFIED)));
}

// Generic test with no ignore files of a an added, modified, and removed file
TEST_F(DiffTest, nonignored_added_modified_and_removed_files) {
  FakeTreeBuilder builder;

  builder.setFile("src/foo/a.txt", "a");
  builder.setFile("src/foo/a", "regular file");
  builder.setFile("src/bar/c", "regular file");
  builder.setFile("src/bar/d.txt", "d", /* executable */ true);
  builder.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("1", builder)->setReady();

  // add a file
  auto builder2 = builder.clone();
  builder2.setFile("src/bar/e.txt", "e");
  builder2.removeFile("src/bar/d.txt");
  builder2.replaceFile("src/foo/a.txt", "aa");
  builder2.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("2", builder2)->setReady();

  auto result = diffCommitsWithGitIgnore(
      builder.getRoot()->get().getObjectId(),
      builder2.getRoot()->get().getObjectId());
  EXPECT_THAT(*result.errors(), UnorderedElementsAre());
  EXPECT_THAT(
      *result.entries(),
      UnorderedElementsAre(
          Pair("src/bar/e.txt", ScmFileStatus::ADDED),
          Pair("src/bar/d.txt", ScmFileStatus::REMOVED),
          Pair("src/foo/a.txt", ScmFileStatus::MODIFIED)));
}

// Directly test that diffAddedTree marks all files as ADDED in tree (no
// gitignore)
TEST_F(DiffTest, nonignored_added_files) {
  FakeTreeBuilder builder;

  builder.setFile("src/foo/a.txt", "a");
  builder.setFile("src/foo/a", "regular file");
  builder.setFile("src/bar/d.txt", "d", /* executable */ true);
  builder.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("1", builder)->setReady();

  // add a subdirectory
  auto builder2 = builder.clone();
  builder2.setFile("src/bar/foo/e.txt", "e");
  builder2.setFile("src/bar/foo/f.txt", "f");

  builder2.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("2", builder2)->setReady();

  auto result = diffCommitsWithGitIgnore(
      builder.getRoot()->get().getObjectId(),
      builder2.getRoot()->get().getObjectId());
  EXPECT_THAT(*result.errors(), UnorderedElementsAre());
  EXPECT_THAT(
      *result.entries(),
      UnorderedElementsAre(
          Pair("src/bar/foo/e.txt", ScmFileStatus::ADDED),
          Pair("src/bar/foo/f.txt", ScmFileStatus::ADDED)));

  // Test calling in directly with path to added entries
  auto callback2 = std::make_unique<ScmStatusDiffCallback>();
  auto topLevelIgnores = std::make_unique<TopLevelIgnores>("", "");
  auto diffContext2 =
      makeDiffContext(callback2.get(), std::move(topLevelIgnores));

  auto result2 =
      getVia(diffAddedTree(
                 diffContext2.get(),
                 RelativePathPiece{"src/bar/foo"},
                 builder2.getStoredTree(RelativePathPiece{"src/bar/foo"})
                     ->get()
                     .getObjectId())
                 .thenValue([callback = std::move(callback2)](auto&&) {
                   return callback->extractStatus();
                 }));
  EXPECT_THAT(*result2.errors(), UnorderedElementsAre());
  EXPECT_THAT(
      *result2.entries(),
      UnorderedElementsAre(
          Pair("src/bar/foo/e.txt", ScmFileStatus::ADDED),
          Pair("src/bar/foo/f.txt", ScmFileStatus::ADDED)));
}

// Directly test that diffRemovedTree marks all files as REMOVED in tree (no
// gitignore)
TEST_F(DiffTest, nonignored_removed_files) {
  FakeTreeBuilder builder;

  builder.setFile("src/foo/b.txt", "b", /* executable */ true);
  builder.setFile("src/bar/c", "regular file");
  builder.setFile("src/bar/foo/e.txt", "e");
  builder.setFile("src/bar/foo/f.txt", "f");
  builder.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("1", builder)->setReady();

  // remove a subdirectory
  auto builder2 = builder.clone();
  builder2.removeFile("src/bar/foo/e.txt");
  builder2.removeFile("src/bar/foo/f.txt");

  builder2.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("2", builder2)->setReady();

  auto result = diffCommitsWithGitIgnore(
      builder.getRoot()->get().getObjectId(),
      builder2.getRoot()->get().getObjectId());
  EXPECT_THAT(*result.errors(), UnorderedElementsAre());
  EXPECT_THAT(
      *result.entries(),
      UnorderedElementsAre(
          Pair("src/bar/foo/e.txt", ScmFileStatus::REMOVED),
          Pair("src/bar/foo/f.txt", ScmFileStatus::REMOVED)));

  // Test calling in directly with path to removed entries
  auto callback2 = std::make_unique<ScmStatusDiffCallback>();
  auto topLevelIgnores = std::make_unique<TopLevelIgnores>("", "");
  auto diffContext2 =
      makeDiffContext(callback2.get(), std::move(topLevelIgnores));

  auto result2 =
      getVia(diffRemovedTree(
                 diffContext2.get(),
                 RelativePathPiece{"src/bar/foo"},
                 builder.getStoredTree(RelativePathPiece{"src/bar/foo"})
                     ->get()
                     .getObjectId())
                 .thenValue([callback = std::move(callback2)](auto&&) {
                   return callback->extractStatus();
                 }));
  EXPECT_THAT(*result2.errors(), UnorderedElementsAre());
  EXPECT_THAT(
      *result2.entries(),
      UnorderedElementsAre(
          Pair("src/bar/foo/e.txt", ScmFileStatus::REMOVED),
          Pair("src/bar/foo/f.txt", ScmFileStatus::REMOVED)));
}

// Tests the case in which a tracked file in source control is modified locally.
// In this case, the file should be recorded as MODIFIED, since it matches
// an ignore rule but was already tracked
TEST_F(DiffTest, diff_trees_with_tracked_ignored_file_modified) {
  FakeTreeBuilder builder;

  builder.setFile("src/foo/a.txt", "a");
  builder.setFile("src/foo/a", "regular file");
  builder.setFile("src/bar/d.txt", "d", /* executable */ true);
  builder.setFile("src/foo/.gitignore", "a.txt\n");
  builder.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("1", builder)->setReady();

  // add a file
  auto builder2 = builder.clone();
  builder2.setFile("src/bar/e.txt", "e");
  builder2.removeFile("src/bar/d.txt");

  // Even though this is modified, it will be ignored because it matches an
  // ignore rule.
  builder2.replaceFile("src/foo/a.txt", "aa");

  builder2.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("2", builder2)->setReady();

  auto result = diffCommitsWithGitIgnore(
      builder.getRoot()->get().getObjectId(),
      builder2.getRoot()->get().getObjectId());
  EXPECT_THAT(*result.errors(), UnorderedElementsAre());
  EXPECT_THAT(
      *result.entries(),
      UnorderedElementsAre(
          Pair("src/bar/e.txt", ScmFileStatus::ADDED),
          Pair("src/bar/d.txt", ScmFileStatus::REMOVED),
          Pair("src/foo/a.txt", ScmFileStatus::MODIFIED)));
}

// Tests the case in which a tracked file in source control is modified locally.
// In this case, the file should be recorded as MODIFIED, since it matches
// an ignore rule but was already tracked
TEST_F(DiffTest, ignored_added_modified_and_removed_files) {
  FakeTreeBuilder builder;

  auto gitIgnoreContents = "a.txt\n";
  builder.setFile("src/foo/a.txt", "a");
  builder.setFile("src/bar/d.txt", "d", /* executable */ true);
  builder.setFile("src/bar/c", "regular file");
  builder.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("1", builder)->setReady();

  // add a file
  auto builder2 = builder.clone();
  builder2.setFile("src/foo/.gitignore", gitIgnoreContents);
  builder2.setFile("src/bar/e.txt", "e");
  builder2.removeFile("src/bar/d.txt");
  builder2.replaceFile("src/foo/a.txt", "aa");

  builder2.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("2", builder2)->setReady();

  auto result = diffCommitsWithGitIgnore(
      builder.getRoot()->get().getObjectId(),
      builder2.getRoot()->get().getObjectId());
  EXPECT_THAT(*result.errors(), UnorderedElementsAre());
  EXPECT_THAT(
      *result.entries(),
      UnorderedElementsAre(
          Pair("src/foo/.gitignore", ScmFileStatus::ADDED),
          Pair("src/bar/e.txt", ScmFileStatus::ADDED),
          Pair("src/bar/d.txt", ScmFileStatus::REMOVED),
          Pair("src/foo/a.txt", ScmFileStatus::MODIFIED)));
}

// Tests that a file that is added that matches a ignore rule is marked as
// ADDED
TEST_F(DiffTest, ignored_added_files) {
  FakeTreeBuilder builder;

  auto gitIgnoreContents = "foo/e.txt";
  builder.setFile("src/foo/e.txt", "e");
  builder.setFile("src/bar/c.txt", "c");
  builder.setFile("src/bar/.gitignore", gitIgnoreContents);
  builder.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("1", builder)->setReady();

  // add a subdirectory
  auto builder2 = builder.clone();
  builder2.setFile("src/bar/foo/e.txt", "e");
  builder2.setFile("src/bar/foo/f.txt", "f");

  builder2.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("2", builder2)->setReady();

  auto result = diffCommitsWithGitIgnore(
      builder.getRoot()->get().getObjectId(),
      builder2.getRoot()->get().getObjectId());
  EXPECT_THAT(*result.errors(), UnorderedElementsAre());
  EXPECT_THAT(
      *result.entries(),
      UnorderedElementsAre(
          Pair("src/bar/foo/e.txt", ScmFileStatus::ADDED),
          Pair("src/bar/foo/f.txt", ScmFileStatus::ADDED)));
}

// Test that a file that is tracked by source control but matches an ignore rule
// and is removed is marked as REMOVED since it was previously tracked by source
// control
TEST_F(DiffTest, ignored_removed_files) {
  FakeTreeBuilder builder;

  auto gitIgnoreContents = "foo";
  builder.setFile("src/foo/a.txt", "a");
  builder.setFile("src/bar/c", "regular file");
  builder.setFile("src/bar/foo/e.txt", "e");
  builder.setFile("src/bar/foo/f.txt", "f");
  builder.setFile("src/bar/.gitignore", gitIgnoreContents);
  builder.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("1", builder)->setReady();

  // remove a subdirectory
  auto builder2 = builder.clone();
  // Even though this file is ignored, it should still be marked as removed
  // since it was previously tracked by source control.
  builder2.removeFile("src/bar/foo/e.txt");
  builder2.removeFile("src/bar/foo/f.txt");

  builder2.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("2", builder2)->setReady();

  auto result = diffCommitsWithGitIgnore(
      builder.getRoot()->get().getObjectId(),
      builder2.getRoot()->get().getObjectId());
  EXPECT_THAT(*result.errors(), UnorderedElementsAre());
  EXPECT_THAT(
      *result.entries(),
      UnorderedElementsAre(
          Pair("src/bar/foo/e.txt", ScmFileStatus::REMOVED),
          Pair("src/bar/foo/f.txt", ScmFileStatus::REMOVED)));
}

TEST_F(DiffTest, ignoreToplevelOnly) {
  FakeTreeBuilder builder;
  auto gitIgnoreContents = "/1.txt\nignore.txt\njunk/\n!important.txt\n";
  builder.setFile(".gitignore", gitIgnoreContents);
  builder.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("1", builder)->setReady();

  auto builder2 = builder.clone();
  // Add some untracked files, some of which match the ignore patterns
  builder2.setFile("1.txt", "new\n");
  builder2.setFile("ignore.txt", "new\n");
  builder2.setFile("src/1.txt", "new\n");
  builder2.setFile("src/foo/ignore.txt", "new\n");
  builder2.mkdir("src/foo/abc");
  builder2.mkdir("src/foo/abc/xyz");
  builder2.setFile("src/foo/abc/xyz/ignore.txt", "new\n");
  builder2.mkdir("junk");
  builder2.setFile("junk/stuff.txt", "new\n");
  // Even though important.txt matches an include rule, the fact that it
  // is inside an excluded directory takes precedence.
  builder2.setFile("junk/important.txt", "new\n");
  builder2.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("2", builder2)->setReady();

  auto result = diffCommitsWithGitIgnore(
      builder.getRoot()->get().getObjectId(),
      builder2.getRoot()->get().getObjectId());

  EXPECT_THAT(*result.errors(), UnorderedElementsAre());
  EXPECT_THAT(
      *result.entries(),
      UnorderedElementsAre(
          std::make_pair("src/1.txt", ScmFileStatus::ADDED),
          std::make_pair("1.txt", ScmFileStatus::ADDED),
          std::make_pair("ignore.txt", ScmFileStatus::ADDED),
          std::make_pair("junk/stuff.txt", ScmFileStatus::ADDED),
          std::make_pair("junk/important.txt", ScmFileStatus::ADDED),
          std::make_pair("src/foo/ignore.txt", ScmFileStatus::ADDED),
          std::make_pair("src/foo/abc/xyz/ignore.txt", ScmFileStatus::ADDED)));
}

// Test with a file that matches a .gitignore pattern but also is already in the
// Tree (so we should report the modification)
TEST_F(DiffTest, ignored_file_local_and_in_tree) {
  FakeTreeBuilder builder;

  auto gitIgnoreContents = "/1.txt\nignore.txt\njunk/\n!important.txt\nxyz\n";
  builder.setFile(".gitignore", gitIgnoreContents);
  builder.setFile("src/foo/abc/xyz/ignore.txt", "test\n");
  builder.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("1", builder)->setReady();

  auto builder2 = builder.clone();
  // Add some untracked files, some of which match the ignore patterns
  builder2.setFile("1.txt", "new\n");
  builder2.setFile("ignore.txt", "new\n");
  builder2.setFile("src/1.txt", "new\n");
  builder2.setFile("src/foo/ignore.txt", "new\n");
  builder2.mkdir("junk");
  builder2.setFile("junk/stuff.txt", "new\n");

  // overwrite a file that already exists and matches the ignore pattern
  builder2.replaceFile("src/foo/abc/xyz/ignore.txt", "modified\n");

  // Even though important.txt matches an include rule, the fact that it
  // is inside an excluded directory takes precedence.
  builder2.setFile("junk/important.txt", "new\n");
  builder2.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("2", builder2)->setReady();

  auto result = diffCommitsWithGitIgnore(
      builder.getRoot()->get().getObjectId(),
      builder2.getRoot()->get().getObjectId());
  EXPECT_THAT(
      *result.entries(),
      UnorderedElementsAre(
          std::make_pair("src/1.txt", ScmFileStatus::ADDED),
          std::make_pair("src/foo/abc/xyz/ignore.txt", ScmFileStatus::MODIFIED),
          std::make_pair("1.txt", ScmFileStatus::ADDED),
          std::make_pair("ignore.txt", ScmFileStatus::ADDED),
          std::make_pair("junk/stuff.txt", ScmFileStatus::ADDED),
          std::make_pair("junk/important.txt", ScmFileStatus::ADDED),
          std::make_pair("src/foo/ignore.txt", ScmFileStatus::ADDED)));
}

// Test with a file that matches a .gitignore pattern but also is already in the
// Tree but removed from mount (so we should report the file removal)
TEST_F(DiffTest, ignored_file_not_local_but_is_in_tree) {
  FakeTreeBuilder builder;

  auto gitIgnoreContents = "/1.txt\nignore.txt\njunk/\n!important.txt\nxyz\n";
  builder.setFile(".gitignore", gitIgnoreContents);
  builder.setFile("src/foo/abc/xyz/ignore.txt", "test\n");
  builder.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("1", builder)->setReady();

  auto builder2 = builder.clone();

  // Add some untracked files, some of which match the ignore patterns
  builder2.setFile("1.txt", "new\n");
  builder2.setFile("ignore.txt", "new\n");
  builder2.setFile("src/1.txt", "new\n");
  builder2.setFile("src/foo/ignore.txt", "new\n");
  builder2.mkdir("junk");
  builder2.setFile("junk/stuff.txt", "new\n");

  // remove a file that already exists and matches the ignore pattern
  builder2.removeFile("src/foo/abc/xyz/ignore.txt");

  // Even though important.txt matches an include rule, the fact that it
  // is inside an excluded directory takes precedence.
  builder2.setFile("junk/important.txt", "new\n");

  builder2.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("2", builder2)->setReady();

  auto result = diffCommitsWithGitIgnore(
      builder.getRoot()->get().getObjectId(),
      builder2.getRoot()->get().getObjectId());
  EXPECT_THAT(
      *result.entries(),
      UnorderedElementsAre(
          std::make_pair("src/1.txt", ScmFileStatus::ADDED),
          std::make_pair("src/foo/abc/xyz/ignore.txt", ScmFileStatus::REMOVED),
          std::make_pair("1.txt", ScmFileStatus::ADDED),
          std::make_pair("ignore.txt", ScmFileStatus::ADDED),
          std::make_pair("junk/stuff.txt", ScmFileStatus::ADDED),
          std::make_pair("junk/important.txt", ScmFileStatus::ADDED),
          std::make_pair("src/foo/ignore.txt", ScmFileStatus::ADDED)));
}

// Test with a .gitignore file in the top-level directory
// and the presence of both of system level and user specific ignore files
TEST_F(DiffTest, ignoreSystemLevelAndUser) {
  FakeTreeBuilder builder;

  auto gitIgnoreContents = "/1.txt\nignore.txt\njunk/\n!important.txt\n";
  builder.setFile(".gitignore", gitIgnoreContents);
  builder.setFile("src/foo/bar.txt", "test\n");
  builder.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("1", builder)->setReady();

  auto builder2 = builder.clone();

  // Add some untracked files, matching either global or user patterns
  builder2.setFile("skip_global.txt", "new\n");
  builder2.setFile("skip_user.txt", "new\n");
  builder2.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("2", builder2)->setReady();

  auto result = diffCommitsWithGitIgnore(
      builder.getRoot()->get().getObjectId(),
      builder2.getRoot()->get().getObjectId(),
      "skip_global.txt\n",
      "skip_user.txt\n");
  EXPECT_THAT(
      *result.entries(),
      UnorderedElementsAre(
          std::make_pair("skip_global.txt", ScmFileStatus::ADDED),
          std::make_pair("skip_user.txt", ScmFileStatus::ADDED)));
}

// Test with a .gitignore file in the top-level directory
// and the presence of user specific ignore file
TEST_F(DiffTest, ignoreUserLevel) {
  FakeTreeBuilder builder;

  auto gitIgnoreContents = "/1.txt\nignore.txt\njunk/\n!important.txt\n";
  builder.setFile(".gitignore", gitIgnoreContents);
  builder.setFile("src/foo/bar.txt", "test\n");
  builder.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("1", builder)->setReady();

  auto builder2 = builder.clone();

  // Add some untracked files, matching either global or user patterns
  builder2.setFile("skip_global.txt", "new\n");
  builder2.setFile("skip_user.txt", "new\n");
  builder2.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("2", builder2)->setReady();

  auto result = diffCommitsWithGitIgnore(
      builder.getRoot()->get().getObjectId(),
      builder2.getRoot()->get().getObjectId(),
      "",
      "skip_user.txt\n");
  EXPECT_THAT(
      *result.entries(),
      UnorderedElementsAre(
          std::make_pair("skip_global.txt", ScmFileStatus::ADDED),
          std::make_pair("skip_user.txt", ScmFileStatus::ADDED)));
}

// Test with a .gitignore file in the top-level directory
// and the presence of system level ignore file
TEST_F(DiffTest, ignoreSystemLevel) {
  FakeTreeBuilder builder;

  auto gitIgnoreContents = "/1.txt\nignore.txt\njunk/\n!important.txt\n";
  builder.setFile(".gitignore", gitIgnoreContents);
  builder.setFile("src/foo/bar.txt", "test\n");
  builder.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("1", builder)->setReady();

  auto builder2 = builder.clone();

  // Add some untracked files, matching either global or user patterns
  builder2.setFile("skip_global.txt", "new\n");
  builder2.setFile("skip_user.txt", "new\n");
  builder2.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("2", builder2)->setReady();

  auto result = diffCommitsWithGitIgnore(
      builder.getRoot()->get().getObjectId(),
      builder2.getRoot()->get().getObjectId(),
      "skip_global.txt\n",
      "");
  EXPECT_THAT(
      *result.entries(),
      UnorderedElementsAre(
          std::make_pair("skip_global.txt", ScmFileStatus::ADDED),
          std::make_pair("skip_user.txt", ScmFileStatus::ADDED)));
}

// Tests the case in which a tracked directory in source control is replaced by
// a file locally, and the directory matches an ignore rule. In this case,
// the file should be recorded as ADDED, since the ignore rule is specifically
// for directories
TEST_F(DiffTest, directory_to_file_with_directory_ignored) {
  FakeTreeBuilder builder;

  auto gitIgnoreContents = "a/b/";
  builder.setFile("a/b.txt", "test\n");
  builder.setFile("a/b/c.txt", "test\n");
  builder.setFile("a/b/d.txt", "test\n");
  builder.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("1", builder)->setReady();

  auto builder2 = builder.clone();

  builder2.removeFile("a/b/c.txt");
  builder2.removeFile("a/b/d.txt");
  builder2.setFile("a/b", "regular file");
  builder2.setFile(".gitignore", gitIgnoreContents);

  builder2.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("2", builder2)->setReady();

  auto result = diffCommitsWithGitIgnore(
      builder.getRoot()->get().getObjectId(),
      builder2.getRoot()->get().getObjectId());
  EXPECT_THAT(
      *result.entries(),
      UnorderedElementsAre(
          std::make_pair("a/b/c.txt", ScmFileStatus::REMOVED),
          std::make_pair("a/b/d.txt", ScmFileStatus::REMOVED),
          std::make_pair("a/b", ScmFileStatus::ADDED),
          std::make_pair(".gitignore", ScmFileStatus::ADDED)));
}

// Tests the case in which a tracked directory in source control is replaced by
// a file locally, and the file matches an ignore rule. In this case, the file
// should be recorded as ADDED, since ignore rules are for untracked
// files/directories.
TEST_F(DiffTest, directory_to_file_with_file_ignored) {
  FakeTreeBuilder builder;

  auto gitIgnoreContents = "a/b";
  builder.setFile("a/b.txt", "test\n");
  builder.setFile("a/b/c.txt", "test\n");
  builder.setFile("a/b/d.txt", "test\n");
  builder.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("1", builder)->setReady();

  auto builder2 = builder.clone();

  builder2.removeFile("a/b/c.txt");
  builder2.removeFile("a/b/d.txt");
  builder2.setFile("a/b", "regular file");
  builder2.setFile(".gitignore", gitIgnoreContents);

  builder2.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("2", builder2)->setReady();

  auto result = diffCommitsWithGitIgnore(
      builder.getRoot()->get().getObjectId(),
      builder2.getRoot()->get().getObjectId());
  EXPECT_THAT(
      *result.entries(),
      UnorderedElementsAre(
          std::make_pair("a/b/c.txt", ScmFileStatus::REMOVED),
          std::make_pair("a/b/d.txt", ScmFileStatus::REMOVED),
          std::make_pair("a/b", ScmFileStatus::ADDED),
          std::make_pair(".gitignore", ScmFileStatus::ADDED)));
}

// Tests the case in which a tracked file in source control is replaced by
// a directory locally, and the file matches an ignore rule. In this case,
// the directory should be recorded as ADDED, since the ignore rule is
// specifically for files
TEST_F(DiffTest, file_to_directory_with_gitignore) {
  FakeTreeBuilder builder;

  auto gitIgnoreContents = "a/b/d\n!a/b/d/";
  builder.setFile("a/b.txt", "test\n");
  builder.setFile("a/b/c.txt", "test\n");
  builder.setFile("a/b/d", "test\n");
  builder.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("1", builder)->setReady();

  auto builder2 = builder.clone();

  builder2.removeFile("a/b/d");
  builder2.mkdir("a/b/d");
  builder2.setFile("a/b/d/e.txt", "test");
  builder2.setFile(".gitignore", gitIgnoreContents);

  builder2.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("2", builder2)->setReady();

  auto result = diffCommitsWithGitIgnore(
      builder.getRoot()->get().getObjectId(),
      builder2.getRoot()->get().getObjectId());
  EXPECT_THAT(
      *result.entries(),
      UnorderedElementsAre(
          std::make_pair("a/b/d", ScmFileStatus::REMOVED),
          std::make_pair("a/b/d/e.txt", ScmFileStatus::ADDED),
          std::make_pair(".gitignore", ScmFileStatus::ADDED)));
}

// Tests the case in which a file is replaced by a directory, and a directory
// is ignored, but a file inside the directory is not ignored.
TEST_F(DiffTest, addIgnoredDirectory) {
  FakeTreeBuilder builder;

  builder.setFile("a/b.txt", "test\n");
  builder.setFile("a/b/c.txt", "test\n");
  builder.setFile("a/b/r", "test\n");
  builder.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("1", builder)->setReady();

  auto builder2 = builder.clone();

  // The following won't be tracked
  builder2.removeFile("a/b/r");
  builder2.mkdir("a/b/r");
  builder2.setFile("a/b/r/e.txt", "ignored");
  builder2.mkdir("a/b/r/d");
  builder2.setFile("a/b/r/d/g.txt", "ignored too");

  // The following should be tracked
  builder2.mkdir("a/b/g");
  builder2.setFile("a/b/g/e.txt", "added");

  builder2.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("2", builder2)->setReady();

  // It is not possible to re-include a file if a parent directory of that file
  // is excluded.
  auto systemIgnore = "a/b/r/\n!a/b/r/d/g.txt\n";
  auto result = diffCommitsWithGitIgnore(
      builder.getRoot()->get().getObjectId(),
      builder2.getRoot()->get().getObjectId(),
      systemIgnore);

  EXPECT_THAT(
      *result.entries(),
      UnorderedElementsAre(
          std::make_pair("a/b/r", ScmFileStatus::REMOVED),
          std::make_pair("a/b/r/e.txt", ScmFileStatus::ADDED),
          std::make_pair("a/b/r/d/g.txt", ScmFileStatus::ADDED),
          std::make_pair("a/b/g/e.txt", ScmFileStatus::ADDED)));
}

// Tests the case in which a file becomes a directory and the directory is
// ignored but the parent directory is not ignored.
TEST_F(DiffTest, nestedGitIgnoreFiles) {
  FakeTreeBuilder builder;

  // a/b/r/e.txt is not ignored.
  builder.setFile("a/b.txt", "test\n");
  builder.setFile("a/b/c.txt", "test\n");
  builder.setFile("a/b/r", "test\n");
  builder.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("1", builder)->setReady();

  auto builder2 = builder.clone();

  auto gitIgnoreContents = "!e.txt\n";
  builder2.removeFile("a/b/r");
  builder2.mkdir("a/b/r");
  builder2.setFile("a/b/r/e.txt", "not ignored");
  builder2.setFile("a/b/r/f.txt", "is ignored");
  builder2.setFile("a/b/r/.gitignore", gitIgnoreContents);

  builder2.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("2", builder2)->setReady();

  auto systemIgnore = "a/b/r/*\n!a/b/r/.gitignore\n";
  auto result = diffCommitsWithGitIgnore(
      builder.getRoot()->get().getObjectId(),
      builder2.getRoot()->get().getObjectId(),
      systemIgnore);
  EXPECT_THAT(
      *result.entries(),
      UnorderedElementsAre(
          std::make_pair("a/b/r", ScmFileStatus::REMOVED),
          std::make_pair("a/b/r/e.txt", ScmFileStatus::ADDED),
          std::make_pair("a/b/r/f.txt", ScmFileStatus::ADDED),
          std::make_pair("a/b/r/.gitignore", ScmFileStatus::ADDED)));
}

// Tests the case in which hidden folders (like .hg/.eden) are not reported
TEST_F(DiffTest, hiddenFolder) {
  FakeTreeBuilder builder;

  builder.setFile("a/b.txt", "test\n");

  builder.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("1", builder)->setReady();

  auto builder2 = builder.clone();

  builder2.setFile("a/c.txt", "not ignored");

  // There should be no mention of this in the results.
  builder2.mkdir(".hg");

  builder2.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("2", builder2)->setReady();

  auto result = diffCommitsWithGitIgnore(
      builder.getRoot()->get().getObjectId(),
      builder2.getRoot()->get().getObjectId());
  EXPECT_THAT(
      *result.entries(),
      UnorderedElementsAre(std::make_pair("a/c.txt", ScmFileStatus::ADDED)));
}

TEST_F(DiffTest, caseSensitivity) {
  FakeTreeBuilder builder1, builder2;

  builder1.setFile("a/b.txt", "test\n");
  builder1.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("1", builder1)->setReady();

  builder2.setFile("a/B.txt", "test\n");
  builder2.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("2", builder2)->setReady();

  auto resultInsensitive = diffCommitsWithGitIgnore(
      builder1.getRoot()->get().getObjectId(),
      builder2.getRoot()->get().getObjectId(),
      "",
      "",
      true,
      CaseSensitivity::Insensitive);
  EXPECT_THAT(*resultInsensitive.entries(), UnorderedElementsAre());

  auto resultSensitive = diffCommitsWithGitIgnore(
      builder1.getRoot()->get().getObjectId(),
      builder2.getRoot()->get().getObjectId(),
      "",
      "",
      true,
      CaseSensitivity::Sensitive);
  EXPECT_THAT(
      *resultSensitive.entries(),
      UnorderedElementsAre(
          Pair("a/b.txt", ScmFileStatus::REMOVED),
          Pair("a/B.txt", ScmFileStatus::ADDED)));
}

struct DirectoryOnlyDiffCallback : public DiffCallback {
 public:
  void ignoredPath(RelativePathPiece path, dtype_t type) override {
    if (type == dtype_t::Dir) {
      data_.wlock()->emplace(path.copy(), ScmFileStatus::IGNORED);
    }
  }

  void addedPath(RelativePathPiece path, dtype_t type) override {
    if (type == dtype_t::Dir) {
      data_.wlock()->emplace(path.copy(), ScmFileStatus::ADDED);
    }
  }

  void removedPath(RelativePathPiece path, dtype_t type) override {
    if (type == dtype_t::Dir) {
      data_.wlock()->emplace(path.copy(), ScmFileStatus::REMOVED);
    }
  }

  void modifiedPath(RelativePathPiece path, dtype_t type) override {
    if (type == dtype_t::Dir) {
      data_.wlock()->emplace(path.copy(), ScmFileStatus::MODIFIED);
    }
  }

  void diffError(RelativePathPiece /*path*/, const folly::exception_wrapper& ew)
      override {
    ew.throw_exception();
  }

  std::unordered_map<RelativePath, ScmFileStatus> extractStatus() {
    auto res = std::move(*data_.wlock());
    return res;
  }

 private:
  folly::Synchronized<std::unordered_map<RelativePath, ScmFileStatus>> data_;
};

TEST_F(DiffTest, directoryDiff) {
  FakeTreeBuilder builder1;

  builder1.setFile("a.txt", "a.txt\n");
  builder1.setFile("a/b.txt", "b.txt\n");
  builder1.setFile("a/c", "c\n");
  builder1.setFile("d/e", "e\n");
  builder1.setFile("d/e2", "e2\n");
  builder1.mkdir("f/g");
  builder1.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("1", builder1)->setReady();

  auto builder2 = builder1.clone();
  // Replace a/c by a directory
  builder2.removeFile("a/c");
  builder2.mkdir("a/c");

  // Remove d/e to force a change to d
  builder2.removeFile("d/e");

  // Replace f/g by a file.
  builder2.removeFile("f/g");
  builder2.setFile("f/g", "g\n");

  // Create a directory at the root.
  builder2.mkdir("h");

  builder2.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("2", builder2)->setReady();

  auto callback = std::make_unique<DirectoryOnlyDiffCallback>();
  auto topLevelIgnores = std::make_unique<TopLevelIgnores>("", "");
  auto diffContext =
      makeDiffContext(callback.get(), std::move(topLevelIgnores));

  getVia(diffTrees(
      diffContext.get(),
      RelativePathPiece{},
      builder1.getRoot()->get().getObjectId(),
      builder2.getRoot()->get().getObjectId()));
  auto status = callback->extractStatus();
  EXPECT_THAT(
      status,
      UnorderedElementsAre(
          // tree -> file
          std::make_pair(RelativePath{"f/g"}, ScmFileStatus::REMOVED),
          // removed sub file for f and d
          std::make_pair(RelativePath{"f"}, ScmFileStatus::MODIFIED),
          std::make_pair(RelativePath{"d"}, ScmFileStatus::MODIFIED),
          // file -> tree
          std::make_pair(RelativePath{"a/c"}, ScmFileStatus::ADDED),
          // added and removed sub-file
          std::make_pair(RelativePath{"a"}, ScmFileStatus::MODIFIED),
          // created directory
          std::make_pair(RelativePath{"h"}, ScmFileStatus::ADDED)));
  // TODO(xavierd): Are we missing a change to the root whenever a file to the
  // root is created/removed?
}

TEST_F(DiffTest, restrictedEntrySkipped) {
  // Set up tree1 with a restricted directory alongside normal files.
  FakeTreeBuilder builder1;
  builder1.setFile("src/main.c", "hello world");
  builder1.setFile("restricted_dir/secret.txt", "secret");
  builder1.setDirIsRestricted("restricted_dir");
  builder1.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("1", builder1)->setReady();

  // tree2: remove the restricted directory, modify normal file.
  auto builder2 = builder1.clone();
  builder2.replaceFile("src/main.c", "hello world v2");
  builder2.removeFile("restricted_dir/secret.txt");
  builder2.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("2", builder2)->setReady();

  // Diff should report src/main.c as modified but NOT report
  // restricted_dir or its contents as removed.
  auto result = getVia(diffCommits("1", "2"));
  EXPECT_THAT(*result.errors(), UnorderedElementsAre());
  EXPECT_THAT(
      *result.entries(),
      UnorderedElementsAre(Pair("src/main.c", ScmFileStatus::MODIFIED)));
}

TEST_F(DiffTest, restrictedEntryAddedSkipped) {
  FakeTreeBuilder builder1;
  builder1.setFile("src/main.c", "hello world");
  builder1.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("1", builder1)->setReady();

  auto builder2 = builder1.clone();
  builder2.replaceFile("src/main.c", "hello world v2");
  builder2.setFile("restricted_dir/secret.txt", "secret");
  builder2.setDirIsRestricted("restricted_dir");
  builder2.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("2", builder2)->setReady();

  // Diff should report the normal file change but not synthesize an added
  // subtree from the restricted directory placeholder.
  auto result = getVia(diffCommits("1", "2"));
  EXPECT_THAT(*result.errors(), UnorderedElementsAre());
  EXPECT_THAT(
      *result.entries(),
      UnorderedElementsAre(Pair("src/main.c", ScmFileStatus::MODIFIED)));
}

TEST_F(DiffTest, restrictedEntryBothPresent) {
  // Both trees have the same restricted directory—diff should skip it.
  FakeTreeBuilder builder1;
  builder1.setFile("src/main.c", "hello world");
  builder1.setFile("restricted_dir/secret.txt", "secret");
  builder1.setDirIsRestricted("restricted_dir");
  builder1.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("1", builder1)->setReady();

  auto builder2 = builder1.clone();
  builder2.replaceFile("restricted_dir/secret.txt", "new secret");
  builder2.setDirIsRestricted("restricted_dir");
  builder2.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("2", builder2)->setReady();

  auto result = getVia(diffCommits("1", "2"));
  EXPECT_THAT(*result.errors(), UnorderedElementsAre());
  // restricted_dir content change should not be reported
  EXPECT_THAT(*result.entries(), UnorderedElementsAre());
}

TEST_F(DiffTest, restrictedOnOneSideSkipsDiff) {
  // tree1: restricted_dir is NOT restricted.
  FakeTreeBuilder builder1;
  builder1.setFile("src/main.c", "hello world");
  builder1.setFile("restricted_dir/secret.txt", "secret");
  builder1.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("1", builder1)->setReady();

  // tree2: restricted_dir IS restricted, with different content.
  auto builder2 = builder1.clone();
  builder2.replaceFile("src/main.c", "hello world v2");
  builder2.replaceFile("restricted_dir/secret.txt", "new secret");
  builder2.setDirIsRestricted("restricted_dir");
  builder2.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("2", builder2)->setReady();

  // The OR-guard in processBothPresent should skip restricted_dir
  // because one side is restricted, even though the other is not.
  auto result = getVia(diffCommits("1", "2"));
  EXPECT_THAT(*result.errors(), UnorderedElementsAre());
  EXPECT_THAT(
      *result.entries(),
      UnorderedElementsAre(Pair("src/main.c", ScmFileStatus::MODIFIED)));
}

TEST_F(DiffTest, filteredDiffSelectsRootsAndMissingSides) {
  FakeTreeBuilder builder1;
  builder1.setFile("a/file.txt", "1");
  builder1.setFile("outside.txt", "1");
  builder1.setFile("x", "file");
  builder1.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("1", builder1)->setReady();

  auto builder2 = builder1.clone();
  builder2.replaceFile("a/file.txt", "2");
  builder2.replaceFile("outside.txt", "2");
  builder2.removeFile("x");
  builder2.setFile("x/y.txt", "y");
  builder2.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("2", builder2)->setReady();

  RootPathMatcher filter{
      {RelativePath{"a"}, RelativePath{"x/y.txt"}, RelativePath{"absent"}},
      {},
      kPathMapDefaultCaseSensitive};
  for (auto roots : {std::pair{"1", "2"}, std::pair{"2", "1"}}) {
    auto result =
        diffFiltered(RootId{roots.first}, RootId{roots.second}, filter);
    EXPECT_THAT(*result.errors(), UnorderedElementsAre());
    EXPECT_THAT(
        *result.entries(),
        UnorderedElementsAre(
            Pair("a/file.txt", ScmFileStatus::MODIFIED),
            Pair(
                "x/y.txt",
                roots.first[0] == '1' ? ScmFileStatus::ADDED
                                      : ScmFileStatus::REMOVED)));
  }
}

TEST_F(DiffTest, sparseRootsFilterFilesBeforeComparingBlobs) {
  FakeTreeBuilder before;
  // The selected names are sparse enough to use direct tree lookups.
  for (int i = 0; i < 64; ++i) {
    before.setFile("other" + std::to_string(i), "unrelated");
  }
  before.setFile("src/image.png", "old");
  before.setFile("src/generated.cpp", "old generated");
  before.setFile("x", "file");
  before.finalize(backingStore_, true);
  backingStore_->putCommit("1", before)->setReady();

  auto after = before.clone();
  after.replaceFile("src/image.png", "new");
  after.replaceFile("src/generated.cpp", "new generated");
  after.removeFile("x");
  after.setFile("x/keep.cpp", "added");
  after.setFile("x/drop.png", "filtered");
  after.setFile("other.cpp", "outside roots");
  after.finalize(backingStore_, true);
  backingStore_->putCommit("2", after)->setReady();

  RootPathMatcher filter{
      {RelativePath{"src"}, RelativePath{"x"}, RelativePath{"missing"}},
      {},
      kPathMapDefaultCaseSensitive};
  for (auto roots : {std::pair{"1", "2"}, std::pair{"2", "1"}}) {
    auto result = diffFiltered(
        RootId{roots.first},
        RootId{roots.second},
        filter,
        {".cpp"},
        {"src/generated.cpp"});
    EXPECT_THAT(*result.errors(), UnorderedElementsAre());
    EXPECT_THAT(
        *result.entries(),
        UnorderedElementsAre(Pair(
            "x/keep.cpp",
            roots.first[0] == '1' ? ScmFileStatus::ADDED
                                  : ScmFileStatus::REMOVED)));
    EXPECT_TRUE(backingStore_->getAuxDataLookups().empty());
  }
}

TEST_F(DiffTest, revisionDiffQueuesOnlyWideSubtrees) {
  class CancelBeforeChild : public ScmStatusDiffCallback {
   public:
    explicit CancelBeforeChild(folly::ManualExecutor& executor)
        : executor{executor} {}

    void modifiedPath(RelativePathPiece path, dtype_t type) override {
      if (type == dtype_t::Dir) {
        executor.add([this] { cancellation.requestCancellation(); });
      } else {
        ScmStatusDiffCallback::modifiedPath(path, type);
      }
    }

    folly::ManualExecutor& executor;
    folly::CancellationSource cancellation;
  };

  for (const auto count : {1, 2, 3}) {
    SCOPED_TRACE(count);
    const auto oldRoot = "old-" + std::to_string(count);
    const auto newRoot = "new-" + std::to_string(count);
    FakeTreeBuilder builder;
    for (int i = 0; i < count; ++i) {
      builder.setFile(
          "dir" + std::to_string(i) + "/file", oldRoot + std::to_string(i));
    }
    builder.finalize(backingStore_, /* setReady */ true);
    backingStore_->putCommit(oldRoot, builder)->setReady();
    auto updated = builder.clone();
    for (int i = 0; i < count; ++i) {
      updated.replaceFile(
          "dir" + std::to_string(i) + "/file", newRoot + std::to_string(i));
    }
    updated.finalize(backingStore_, /* setReady */ true);
    backingStore_->putCommit(newRoot, updated)->setReady();

    const auto treeId = [](FakeTreeBuilder& tree, int i) {
      auto dir = "dir" + std::to_string(i);
      return tree.getStoredTree(RelativePathPiece{dir})->get().getObjectId();
    };
    const auto& fetchContext = ObjectFetchContext::getNullContext();
    const bool narrow = count == 1;
    if (narrow) {
      for (auto* tree : {&builder, &updated}) {
        getVia(store_->getTree(treeId(*tree, 0), fetchContext));
      }
    }

    CancelBeforeChild callback{executor_};
    DiffContext context{
        &callback,
        callback.cancellation.getToken(),
        fetchContext,
        true,
        kPathMapDefaultCaseSensitive,
        store_,
        nullptr};
    context.revisionDiffWorkerCount = 2;
    auto task = folly::coro::co_invoke([&]() -> folly::coro::Task<void> {
      co_await co_diffRoots(&context, RootId{oldRoot}, RootId{newRoot});
    });
    folly::coro::co_withExecutor(&executor_, std::move(task))
        .start()
        .via(&executor_)
        .getVia(&executor_);
    // Drain the test cancellation turn even if the narrow walk completed
    // inline.
    executor_.drain();
    EXPECT_TRUE(callback.cancellation.isCancellationRequested());
    auto result = callback.extractStatus();
    EXPECT_TRUE(result.errors()->empty());
    if (narrow) {
      EXPECT_THAT(
          *result.entries(),
          UnorderedElementsAre(Pair("dir0/file", ScmFileStatus::MODIFIED)));
    } else {
      // Cancellation skips the queued pair; a third child runs inline.
      const auto inlineChildren = count == 3 ? 1 : 0;
      EXPECT_EQ(inlineChildren, result.entries()->size());
      size_t accesses = 0;
      for (int i = 0; i < count; ++i) {
        for (auto* tree : {&builder, &updated}) {
          accesses += backingStore_->getAccessCount(treeId(*tree, i));
        }
      }
      EXPECT_EQ(2 * inlineChildren, accesses);
    }
  }
}

TEST_F(DiffTest, filteredDiffPrunesExcludedRoots) {
  FakeTreeBuilder builder1;
  builder1.setFile("a/keep.txt", "keep1");
  builder1.setFile("a/gen/out.txt", "gen1");
  builder1.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("1", builder1)->setReady();

  auto builder2 = builder1.clone();
  builder2.replaceFile("a/keep.txt", "keep2");
  builder2.replaceFile("a/gen/out.txt", "gen2");
  builder2.finalize(backingStore_, /* setReady */ true);
  backingStore_->putCommit("2", builder2)->setReady();

  RootPathMatcher filter{
      {RelativePath{"a"}, RelativePath{"a/keep.txt"}, RelativePath{"a"}},
      {RelativePath{"a/gen"}},
      kPathMapDefaultCaseSensitive};
  auto result = diffFiltered(RootId{"1"}, RootId{"2"}, filter);
  EXPECT_THAT(*result.errors(), UnorderedElementsAre());
  EXPECT_THAT(
      *result.entries(),
      UnorderedElementsAre(Pair("a/keep.txt", ScmFileStatus::MODIFIED)));
  for (auto* builder : {&builder1, &builder2}) {
    auto treeId =
        builder->getStoredTree(RelativePathPiece{"a/gen"})->get().getObjectId();
    EXPECT_EQ(0, backingStore_->getAccessCount(treeId));
  }
}
