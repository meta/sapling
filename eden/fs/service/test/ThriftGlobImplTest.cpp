/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#include "eden/fs/service/ThriftGlobImpl.h"

#include <fb303/ServiceData.h>
#include <folly/Portability.h>
#include <folly/Range.h>
#include <folly/coro/GtestHelpers.h>
#include <folly/coro/Task.h>
#include <folly/executors/ManualExecutor.h>
#include <gtest/gtest.h>
#include <cstddef>
#include <memory>
#include <thread>

#if FOLLY_SANITIZE_THREAD
#include <sanitizer/tsan_interface.h>
#endif

#include "eden/fs/inodes/InodeMap.h"
#include "eden/fs/service/gen-cpp2/eden_types.h"
#include "eden/fs/store/ObjectFetchContext.h"
#include "eden/fs/telemetry/EdenStats.h"
#include "eden/fs/testharness/FakeTreeBuilder.h"
#include "eden/fs/testharness/TestMount.h"
#include "eden/fs/testharness/TestServerState.h"
#include "eden/fs/utils/GlobMatcher.h"

namespace facebook::eden {

std::tuple<size_t, size_t> getInodeCounters(InodeMap* map) {
  auto counter = map->getInodeCounts();
  auto loaded = counter.fileCount + counter.treeCount;
  auto unloaded = counter.unloadedInodeCount;
  return std::make_tuple(loaded, unloaded);
}

void assertInodeCounters(
    InodeMap* map,
    size_t expectedLoaded,
    size_t expectedUnloaded) {
  auto [loaded, unloaded] = getInodeCounters(map);
  ASSERT_EQ(loaded, expectedLoaded);
  ASSERT_EQ(unloaded, expectedUnloaded);
}

std::vector<std::string> getMatchingFiles(const Glob& result) {
  std::vector<std::string> matchingFiles;
  for (const auto& path : *result.matchingFiles()) {
    matchingFiles.emplace_back(path.asString());
  }
  return matchingFiles;
}

TEST(ThriftGlobPrefetchTest, releasesLocksBeforeResumingOnAnotherThread) {
  constexpr folly::StringPiece kFileName{"file.txt"};
  constexpr folly::StringPiece kContents{"contents"};
  FakeTreeBuilder builder;
  builder.setFile(kFileName, kContents);
  TestMount mount{builder};
  auto serverState = createTestServerState();
  PrefetchParams params;
  params.returnPrefetchedFiles() = true;
  ThriftGlobImpl globber{params};
  auto runGlob = [&]() -> folly::coro::movable_task<std::unique_ptr<Glob>> {
    co_return co_await globber.glob(
        mount.getEdenMount(),
        serverState,
        {kFileName.str()},
        ObjectFetchContext::getNullContext());
  };
  folly::ManualExecutor executor;
  auto result = folly::coro::co_withExecutor(&executor, runGlob()).start();

  // The root is already loaded, so the first suspension reschedules the
  // prefetch batch. Complete it on another thread, as a thread pool can do.
  ASSERT_EQ(executor.step(), 1);
  ASSERT_FALSE(result.isReady());
  std::thread([&] { executor.drain(); }).join();
  ASSERT_TRUE(result.isReady());
  const std::vector<std::string> expectedFiles{kFileName.str()};
  EXPECT_EQ(expectedFiles, getMatchingFiles(*std::move(result).get()));

#if FOLLY_SANITIZE_THREAD
  // A read lock held across the suspension is released on the worker, leaving
  // stale ownership on this thread even after the glob has completed.
  __tsan_check_no_mutexes_held();
#endif
}

class ThriftGlobImplTest : public ::testing::Test {
 protected:
  void SetUp() override {
    builder_.setFile("foo/bar/dir1/file.txt", "contents");
    builder_.setFile("foo/bar/dir2/file.txt", "contents");
    builder_.setFile("foo/.hidden/file.txt", "contents");
    builder_.setFile("other/bar/dir1/file.txt", "contents");
    mount_.initialize(builder_);
  }

  FakeTreeBuilder builder_;
  TestMount mount_;
};

CO_TEST_F(ThriftGlobImplTest, testGlobFilesNotLoadingInode) {
  auto serverState = createTestServerState();
  auto edenMount = mount_.getEdenMount();
  auto* inodeMap = edenMount->getInodeMap();

  // We get the loaded number before the thrift call. We always load root tree
  // after initialize.
  auto [loaded, unloaded] = getInodeCounters(inodeMap);

  std::string glob{"**/*.txt"};
  auto globber = ThriftGlobImpl{GlobParams{}};
  auto result = co_await globber.glob(
      edenMount,
      serverState,
      std::vector<std::string>{"**/*.txt"},
      ObjectFetchContext::getNullContext());

  const std::vector<std::string> expectedFiles{
      "foo/bar/dir1/file.txt",
      "foo/bar/dir2/file.txt",
      "other/bar/dir1/file.txt",
  };
  EXPECT_EQ(expectedFiles, getMatchingFiles(*result));

  // Then we compare the number, both counter should remain the same before and
  // after the call.
  assertInodeCounters(inodeMap, loaded, unloaded);

  // Then we read these two files, making sure they are loaded
  auto content1 = mount_.readFile("foo/bar/dir1/file.txt");
  auto content2 = mount_.readFile("foo/bar/dir2/file.txt");

  // We should observe the loaded counter to be up by 6. Inodes loaded here are:
  // - foo
  // - foo/bar
  // - foo/bar/dir1
  // - foo/bar/dir1/file.txt
  // - foo/bar/dir2
  // - foo/bar/dir2/file.txt
  assertInodeCounters(inodeMap, loaded + 6, unloaded);
}

CO_TEST_F(ThriftGlobImplTest, returnsExactAndWildcardPaths) {
  auto serverState = createTestServerState();
  auto edenMount = mount_.getEdenMount();
  auto fetchContext = ObjectFetchContext::getNullContext();

  auto exactGlobber = ThriftGlobImpl{GlobParams{}};
  auto exactResult = co_await exactGlobber.glob(
      edenMount, serverState, {"foo/bar/dir1/file.txt"}, fetchContext);
  const std::vector<std::string> expectedExact{"foo/bar/dir1/file.txt"};
  EXPECT_EQ(expectedExact, getMatchingFiles(*exactResult));

  auto wildcardGlobber = ThriftGlobImpl{GlobParams{}};
  auto wildcardResult = co_await wildcardGlobber.glob(
      edenMount, serverState, {"foo/bar/*/file.txt"}, fetchContext);
  const std::vector<std::string> expectedWildcard{
      "foo/bar/dir1/file.txt", "foo/bar/dir2/file.txt"};
  EXPECT_EQ(expectedWildcard, getMatchingFiles(*wildcardResult));
}

CO_TEST_F(ThriftGlobImplTest, returnsPathsRelativeToSearchRoot) {
  auto serverState = createTestServerState();
  auto edenMount = mount_.getEdenMount();
  GlobParams params;
  params.searchRoot() = "foo/bar";

  auto globber = ThriftGlobImpl{params};
  auto result = co_await globber.glob(
      edenMount,
      serverState,
      {"*/file.txt"},
      ObjectFetchContext::getNullContext());

  const std::vector<std::string> expected{"dir1/file.txt", "dir2/file.txt"};
  EXPECT_EQ(expected, getMatchingFiles(*result));
}

CO_TEST_F(ThriftGlobImplTest, suppressesResultPathsForPrefetch) {
  auto serverState = createTestServerState();
  auto edenMount = mount_.getEdenMount();
  PrefetchParams params;
  params.returnPrefetchedFiles() = false;

  auto globber = ThriftGlobImpl{params};
  auto result = co_await globber.glob(
      edenMount,
      serverState,
      {"**/*.txt"},
      ObjectFetchContext::getNullContext());

  EXPECT_TRUE(result->matchingFiles()->empty());
}

CO_TEST_F(ThriftGlobImplTest, testRecursiveGlobMatchesMultiComponentSuffix) {
  auto serverState = createTestServerState();
  auto edenMount = mount_.getEdenMount();

  auto globber = ThriftGlobImpl{GlobParams{}};
  auto result = co_await globber.glob(
      edenMount,
      serverState,
      std::vector<std::string>{"**/bar/dir1/file.txt"},
      ObjectFetchContext::getNullContext());

  const std::vector<std::string> expectedFiles{
      "foo/bar/dir1/file.txt",
      "other/bar/dir1/file.txt",
  };
  EXPECT_EQ(expectedFiles, getMatchingFiles(*result));
}

CO_TEST_F(ThriftGlobImplTest, handlesAdjacentRecursiveComponents) {
  auto serverState = createTestServerState();
  auto edenMount = mount_.getEdenMount();

  auto globber = ThriftGlobImpl{GlobParams{}};
  auto result = co_await globber.glob(
      edenMount,
      serverState,
      {"**/**/file.txt"},
      ObjectFetchContext::getNullContext());
  const std::vector<std::string> expected{
      "foo/bar/dir1/file.txt",
      "foo/bar/dir2/file.txt",
      "other/bar/dir1/file.txt",
  };
  EXPECT_EQ(expected, getMatchingFiles(*result));
}

CO_TEST_F(ThriftGlobImplTest, dedupesOverlappingSuffixPatterns) {
  auto serverState = createTestServerState();
  auto edenMount = mount_.getEdenMount();

  auto globber = ThriftGlobImpl{GlobParams{}};
  auto result = co_await globber.glob(
      edenMount,
      serverState,
      {"**/bar/dir1/file.txt", "**/bar/dir2/file.txt"},
      ObjectFetchContext::getNullContext());
  const std::vector<std::string> expected{
      "foo/bar/dir1/file.txt",
      "foo/bar/dir2/file.txt",
      "other/bar/dir1/file.txt",
  };
  EXPECT_EQ(expected, getMatchingFiles(*result));
}

TEST_F(ThriftGlobImplTest, recordsMemoLimitBreachesInOds) {
  auto serverState = createTestServerState();
  auto& stats = serverState->getStats();
  auto counterName = std::string{
      stats->getName(&GlobStats::memoizedFailureStateLimitExceeded)};
  stats->flush();
  auto before = facebook::fb303::ServiceData::get()
                    ->getCounterIfExists(counterName + ".sum")
                    .value_or(0);

  std::string text(8, 'a');
  std::string glob;
  for (size_t idx = 0; idx < 8; ++idx) {
    glob += "*a";
  }
  glob += "b";

  auto matcher = GlobMatcher::create(glob, GlobOptions::DEFAULT).value();
  auto options = serverState->getGlobMatchOptions();
  options.maxMemoizedFailureStates = 4;
  EXPECT_FALSE(matcher.match(text, options));

  stats->flush();
  auto after = facebook::fb303::ServiceData::get()
                   ->getCounterIfExists(counterName + ".sum")
                   .value_or(0);
  EXPECT_EQ(before + 1, after);
}

CO_TEST_F(ThriftGlobImplTest, missingSearchRootWithSuppressedFileList) {
  auto serverState = createTestServerState();
  auto edenMount = mount_.getEdenMount();
  auto fetchContext = ObjectFetchContext::getNullContext();

  GlobParams listing;
  listing.searchRoot() = "does/not/exist";
  auto listingGlobber = ThriftGlobImpl{listing};
  auto listed = co_await folly::coro::co_awaitTry(
      listingGlobber.glob(edenMount, serverState, {"**/*.txt"}, fetchContext));
  EXPECT_TRUE(listed.hasException());

  GlobParams suppressed;
  suppressed.searchRoot() = "does/not/exist";
  suppressed.suppressFileList() = true;
  suppressed.prefetchFiles() = true;
  auto suppressedGlobber = ThriftGlobImpl{suppressed};
  auto quiet = co_await folly::coro::co_awaitTry(suppressedGlobber.glob(
      edenMount, serverState, {"**/*.txt"}, fetchContext));
  EXPECT_TRUE(quiet.hasException());
}

} // namespace facebook::eden
