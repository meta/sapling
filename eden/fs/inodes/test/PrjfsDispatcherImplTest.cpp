/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#ifdef _WIN32

#include <gtest/gtest.h>

#include <process.h>

#include <atomic>
#include <functional>
#include <memory>
#include <stdexcept>
#include <string>
#include <system_error>
#include <unordered_map>
#include <utility>
#include <variant>

#include <folly/executors/InlineExecutor.h>
#include <folly/portability/Windows.h>

#include "eden/common/utils/PathFuncs.h"
#include "eden/fs/inodes/PrjfsDispatcherImpl.h"
#include "eden/fs/journal/Journal.h"
#include "eden/fs/prjfs/PrjfsChannel.h"
#include "eden/fs/prjfs/PrjfsRequestContext.h"
#include "eden/fs/store/ObjectFetchContext.h"
#include "eden/fs/testharness/FakeBackingStore.h"
#include "eden/fs/testharness/FakeTreeBuilder.h"
#include "eden/fs/testharness/TestMount.h"

namespace facebook::eden {

namespace {

// Stack reservation for the constrained-stack helper below. Following
// a/b/c/d/e/f/g/loop -> loop exhausts kMaxSymlinkChainDepth (40) symlink
// follows, and the recursive resolver nests one continuation per path
// component per follow: 40 * 8 = 320 levels. Each level costs roughly 2 KiB
// of native stack when continuations complete inline (measured on Linux x64
// opt), so the recursive implementation needs ~660 KiB and overflows this
// reservation with STATUS_STACK_OVERFLOW. An iterative resolver keeps its
// state in a heap-allocated coroutine frame and stays around 1 KiB.
constexpr unsigned int kConstrainedStackSize = 256 * 1024;

class CountingFetchContext final : public ObjectFetchContext {
 public:
  void didFetch(ObjectType type, const ObjectId&, Origin, uint64_t = 0)
      override {
    if (type == ObjectType::Blob) {
      blobFetchCount_.fetch_add(1, std::memory_order_relaxed);
    }
  }

  Cause getCause() const override {
    return Cause::Unknown;
  }

  const std::unordered_map<std::string, std::string>* getRequestInfo()
      const override {
    return nullptr;
  }

  size_t getBlobFetchCount() const {
    return blobFetchCount_.load(std::memory_order_relaxed);
  }

 private:
  std::atomic<size_t> blobFetchCount_{0};
};

struct ConstrainedStackTask {
  std::function<bool()> fn;
  bool result = false;
};

unsigned __stdcall runConstrainedStackTask(void* arg) {
  auto* task = static_cast<ConstrainedStackTask*>(arg);
  task->result = task->fn();
  return 0;
}

// Runs `fn` to completion on a thread whose stack is reserved at
// kConstrainedStackSize, joins it, and returns the result.
bool runOnConstrainedStackThread(std::function<bool()> fn) {
  ConstrainedStackTask task{std::move(fn)};
  auto handle = reinterpret_cast<HANDLE>(_beginthreadex(
      /*security=*/nullptr,
      kConstrainedStackSize,
      &runConstrainedStackTask,
      &task,
      STACK_SIZE_PARAM_IS_A_RESERVATION,
      /*thrdaddr=*/nullptr));
  if (handle == nullptr) {
    throw std::runtime_error("failed to create constrained-stack thread");
  }
  WaitForSingleObject(handle, INFINITE);
  CloseHandle(handle);
  return task.result;
}

} // namespace

class PrjfsDispatcherImplTest : public ::testing::Test {
 protected:
  void SetUp() override {
    builder_.setFile("adir/file.txt", "contents");
    // Mirrors the production shape from S697276: a deep multi-component path
    // whose last component is a self-referential symlink.
    builder_.setSymlink("a/b/c/d/e/f/g/loop", "loop");
    builder_.setSymlink("again", ".");
    builder_.setSymlink("shallow", "adir");
    mount_.initialize(builder_);
    dispatcher_ =
        std::make_unique<PrjfsDispatcherImpl>(mount_.getEdenMount().get());
  }

  // Symlink targets reach determineTargetType with '\' separators, because the
  // callers normalize '/' to '\' before calling; mirror that here.
  std::variant<AbsolutePath, RelativePath> classify(
      RelativePath symlink,
      const std::string& target) {
    return dispatcher_->determineTargetType(std::move(symlink), target);
  }

  FakeTreeBuilder builder_;
  TestMount mount_;
  std::unique_ptr<PrjfsDispatcherImpl> dispatcher_;
};

TEST_F(PrjfsDispatcherImplTest, readCarriesMountRequestInfo) {
  const auto& mount = *mount_.getEdenMount();
  auto& server = *mount_.getServerState();
  auto& dispatcher = *dispatcher_;
  PrjfsChannel channel{
      mount.getPath(),
      std::move(dispatcher_),
      server.getReloadableConfig(),
      &mount.getStraceLogger(),
      server.getEdenFsEventsLogger(),
      server.getFaultInjector(),
      server.getProcessInfoCache(),
      mount.getCheckoutConfig()->getRepoGuid(),
      /*enableWindowsSymlinks=*/true,
      server.getNotifier(),
      mount.getInvalidationThreadPool()};
  PRJ_CALLBACK_DATA data{};
  data.TriggeringProcessId = 1234;
  PrjfsRequestContext request{
      channel.getInner(), data, PrjfsTraceCallType::GET_FILE_DATA, nullptr};
  request.startRequest(
      dispatcher.getStats().copy(), &PrjfsStats::read, nullptr);

  const auto& store = mount_.getBackingStore();
  store->startRecordingFetchContexts();
  EXPECT_EQ(
      "contents",
      dispatcher
          .read(RelativePath{"adir/file.txt"}, request.getObjectFetchContext())
          .get());
  auto fetch = store->takeLastFetchContext();
  ASSERT_TRUE(fetch);
  ASSERT_NE(nullptr, fetch->getRequestInfo());
  EXPECT_EQ(fetch->getRequestInfo(), mount.getMountRequestInfo().get());
  EXPECT_EQ(fetch->getClientPid(), ProcessId{1234});
}

// A symlink whose target is a bare drive-letter absolute path (C:\...) pointing
// inside the mount must resolve to the corresponding in-mount RelativePath.
TEST_F(
    PrjfsDispatcherImplTest,
    driveLetterAbsoluteInsideMountResolvesRelative) {
  auto target =
      mount_.getEdenMount()->getPath().stringWithoutUNC() + "\\adir\\file.txt";

  auto result = classify(RelativePath{"link"}, target);

  ASSERT_TRUE(std::holds_alternative<RelativePath>(result));
  EXPECT_EQ(RelativePath{"adir/file.txt"}, std::get<RelativePath>(result));
}

// The UNC form (\\?\C:\...) of an in-mount absolute target must resolve the
// same way; this already worked and must keep working.
TEST_F(PrjfsDispatcherImplTest, uncAbsoluteInsideMountResolvesRelative) {
  auto target =
      mount_.getEdenMount()->getPath().asString() + "\\adir\\file.txt";

  auto result = classify(RelativePath{"link"}, target);

  ASSERT_TRUE(std::holds_alternative<RelativePath>(result));
  EXPECT_EQ(RelativePath{"adir/file.txt"}, std::get<RelativePath>(result));
}

// An absolute target OUTSIDE the mount stays absolute (resolved by the OS).
TEST_F(PrjfsDispatcherImplTest, driveLetterAbsoluteOutsideMountStaysAbsolute) {
  auto result =
      classify(RelativePath{"link"}, "C:\\definitely\\outside\\the\\mount");

  EXPECT_TRUE(std::holds_alternative<AbsolutePath>(result));
}

// A relative target is resolved against the symlink's own directory.
TEST_F(PrjfsDispatcherImplTest, relativeTargetJoinsSymlinkDirectory) {
  auto result = classify(RelativePath{"adir/link"}, "file.txt");

  ASSERT_TRUE(std::holds_alternative<RelativePath>(result));
  EXPECT_EQ(RelativePath{"adir/file.txt"}, std::get<RelativePath>(result));
}

// The recursive implementation crashed with STATUS_STACK_OVERFLOW under this
// same constrained stack and inline-executor drive (see the parent commit);
// the iterative resolver keeps its state in a heap-allocated coroutine frame
// and completes within the reservation.
TEST_F(
    PrjfsDispatcherImplTest,
    selfReferentialSymlinkFailsWithinConstrainedStack) {
  auto result = runOnConstrainedStackThread([&] {
    return dispatcher_
        ->isFinalSymlinkPathDirectory(
            RelativePath{"a/b/c/d/e/f/g/loop"},
            "loop",
            ObjectFetchContext::getNullContext())
        .semi()
        .via(&folly::InlineExecutor::instance())
        .get();
  });

  EXPECT_FALSE(result);
}

TEST_F(PrjfsDispatcherImplTest, shallowSymlinkStillResolves) {
  auto future = dispatcher_->isFinalSymlinkPathDirectory(
      RelativePath{"shallow"}, "adir", ObjectFetchContext::getNullContext());

  EXPECT_TRUE(std::move(future).get());
}

// A self-referential symlink reproduces the same resolution state after one
// follow, so cycle detection gives up right there: one blob fetch instead of
// exhausting the kMaxSymlinkChainDepth (40) follow budget, with the same
// give-up value (the original path) that depth exhaustion produces.
TEST_F(PrjfsDispatcherImplTest, selfReferentialSymlinkDetectedAfterOneFollow) {
  auto context = makeRefPtr<CountingFetchContext>();

  auto result = dispatcher_
                    ->resolveSymlinkPath(
                        RelativePath{"a/b/c/d/e/f/g/loop"},
                        context.as<ObjectFetchContext>())
                    .get();

  ASSERT_TRUE(std::holds_alternative<RelativePath>(result));
  EXPECT_EQ(RelativePath{"a/b/c/d/e/f/g/loop"}, std::get<RelativePath>(result));
  EXPECT_EQ(1u, context->getBlobFetchCount());
}

// The "again" symlink is legitimately followed twice while resolving
// again/again/adir: the same symlink is hit in two different resolution
// states (again/again/adir, then again/adir). Pinning the exact follow count
// rules out any cycle detection that naively bails on "already followed this
// symlink".
TEST_F(PrjfsDispatcherImplTest, repeatedSymlinkFollowsCountedExactly) {
  auto context = makeRefPtr<CountingFetchContext>();

  auto result = dispatcher_
                    ->resolveSymlinkPath(
                        RelativePath{"again/again/adir"},
                        context.as<ObjectFetchContext>())
                    .get();

  ASSERT_TRUE(std::holds_alternative<RelativePath>(result));
  EXPECT_EQ(RelativePath{"adir"}, std::get<RelativePath>(result));
  EXPECT_EQ(2u, context->getBlobFetchCount());
}

TEST_F(PrjfsDispatcherImplTest, repeatedSymlinkWithShrinkingSuffixResolves) {
  auto result = dispatcher_
                    ->resolveSymlinkPath(
                        RelativePath{"again/again/adir"},
                        ObjectFetchContext::getNullContext())
                    .get();

  ASSERT_TRUE(std::holds_alternative<RelativePath>(result));
  EXPECT_EQ(RelativePath{"adir"}, std::get<RelativePath>(result));
}

TEST_F(PrjfsDispatcherImplTest, dirRenamedNormalizesJournalPaths) {
  auto& journal = mount_.getEdenMount()->getJournal();
  const auto mountPath = mount_.getEdenMount()->getPath();

  auto latestFileDelta = [&]() {
    FileChangeJournalDelta captured;
    bool found = false;
    journal.forEachDelta(
        1,
        1,
        [&](const FileChangeJournalDelta& delta) {
          captured.type = delta.type;
          captured.isPrjfsDirectoryRename = delta.isPrjfsDirectoryRename;
          captured.isPath1Valid = delta.isPath1Valid;
          captured.path1 = delta.path1.copy();
          captured.info1 = delta.info1;
          captured.isPath2Valid = delta.isPath2Valid;
          captured.path2 = delta.path2.copy();
          captured.info2 = delta.info2;
          found = true;
          return false;
        },
        [](const RootUpdateJournalDelta&) { return false; });
    EXPECT_TRUE(found);
    return captured;
  };

  // In-mount rename: reconcile old (absent on disk) and new (present on disk),
  // then record the marker with '/' separators.
  mount_.mkdir("from");
  mount_.mkdir("from/dir");
  ensureDirectoryExists(mountPath + RelativePath{"to/dir"});
  dispatcher_
      ->dirRenamed(
          RelativePath{"from\\dir"},
          RelativePath{"to\\dir"},
          ObjectFetchContext::getNullContext())
      .semi()
      .via(dispatcher_->getNotificationExecutor())
      .get();
  {
    auto marker = latestFileDelta();
    EXPECT_TRUE(marker.isPrjfsDirectoryRename);
    EXPECT_EQ(dtype_t::Dir, marker.type);
    EXPECT_TRUE(marker.isPath1Valid);
    EXPECT_EQ("from/dir", marker.path1.asString());
    EXPECT_EQ(PathChangeInfo(true, false), marker.info1);
    EXPECT_TRUE(marker.isPath2Valid);
    EXPECT_EQ("to/dir", marker.path2.asString());
    EXPECT_EQ(PathChangeInfo(false, true), marker.info2);
  }
  EXPECT_THROW(mount_.getTreeInode("from/dir"), std::system_error);
  EXPECT_NO_THROW(mount_.getTreeInode("to/dir"));

  // Move into mount: empty oldPath.
  ensureDirectoryExists(mountPath + RelativePath{"moved_in/dir"});
  dispatcher_
      ->dirRenamed(
          RelativePath{},
          RelativePath{"moved_in\\dir"},
          ObjectFetchContext::getNullContext())
      .semi()
      .via(dispatcher_->getNotificationExecutor())
      .get();
  {
    auto marker = latestFileDelta();
    EXPECT_TRUE(marker.isPrjfsDirectoryRename);
    EXPECT_EQ(dtype_t::Dir, marker.type);
    EXPECT_TRUE(marker.isPath1Valid);
    EXPECT_EQ("moved_in/dir", marker.path1.asString());
    EXPECT_EQ(PathChangeInfo(false, true), marker.info1);
    EXPECT_FALSE(marker.isPath2Valid);
  }
  EXPECT_NO_THROW(mount_.getTreeInode("moved_in/dir"));

  // Move out of mount: empty newPath.
  mount_.mkdir("moved_out");
  mount_.mkdir("moved_out/dir");
  dispatcher_
      ->dirRenamed(
          RelativePath{"moved_out\\dir"},
          RelativePath{},
          ObjectFetchContext::getNullContext())
      .semi()
      .via(dispatcher_->getNotificationExecutor())
      .get();
  {
    auto marker = latestFileDelta();
    EXPECT_TRUE(marker.isPrjfsDirectoryRename);
    EXPECT_EQ(dtype_t::Dir, marker.type);
    EXPECT_TRUE(marker.isPath1Valid);
    EXPECT_EQ("moved_out/dir", marker.path1.asString());
    EXPECT_EQ(PathChangeInfo(true, false), marker.info1);
    EXPECT_FALSE(marker.isPath2Valid);
  }
  EXPECT_THROW(mount_.getTreeInode("moved_out/dir"), std::system_error);
}

} // namespace facebook::eden

#endif
