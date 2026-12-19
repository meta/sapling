/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#ifndef _WIN32

#include <cerrno>
#include <chrono>
#include <cstring>
#include <system_error>
#include <thread>
#include "eden/common/utils/UnboundedQueueExecutor.h"
#include "eden/fs/inodes/TreeInode.h"
#include "eden/fs/testharness/FakeBackingStore.h"
#include "eden/fs/testharness/FakeFuse.h"
#include "eden/fs/testharness/FakeTreeBuilder.h"
#include "eden/fs/testharness/TestMount.h"

#include <folly/executors/ManualExecutor.h>
#include <folly/io/async/EventBase.h>
#include <folly/io/async/ScopedEventBaseThread.h>
#include <folly/logging/xlog.h>
#include <folly/testing/TestUtils.h>
#include <gmock/gmock.h>
#include <gtest/gtest.h>

using namespace facebook::eden;
using namespace std::chrono_literals;
using folly::Future;
using folly::Unit;
using std::make_shared;

namespace {

/**
 * The FUSE tests wait for work to finish on a thread pool. 250ms is too short
 * for the test to reliably test under heavy system load (such as when stress
 * testing), so wait for 10 seconds.
 */
constexpr std::chrono::seconds kWaitTimeout = 10s;

FakeFuse::Response recvResponseAndDrain(
    TestMount& testMount,
    const std::shared_ptr<FakeFuse>& fuse) {
  fuse->setTimeout(10ms);

  auto deadline = std::chrono::steady_clock::now() + kWaitTimeout;
  while (true) {
    testMount.drainServerExecutor();
    try {
      return fuse->recvResponse();
    } catch (const std::system_error& ex) {
      if (ex.code().value() != EAGAIN && ex.code().value() != EWOULDBLOCK) {
        throw;
      }
      if (std::chrono::steady_clock::now() > deadline) {
        throw;
      }
      std::this_thread::sleep_for(10ms);
    }
  }
}

// Closes the FakeFuse device and waits for the mount's FUSE channel to stop.
void closeFuseAndWait(TestMount& testMount, FakeFuse& fuse) {
  fuse.close();
  auto fuseCompletionFuture =
      testMount.getEdenMount()->getFsChannelCompletionFuture();
  const auto deadline = std::chrono::steady_clock::now() + kWaitTimeout;
  while (!fuseCompletionFuture.isReady()) {
    ASSERT_LT(std::chrono::steady_clock::now(), deadline)
        << "fuse completion future not ready within timeout";
    testMount.drainServerExecutor();
  }
}

} // namespace

TEST(FuseTest, initMount) {
  auto builder1 = FakeTreeBuilder();
  builder1.setFile("src/main.c", "int main() { return 0; }\n");
  builder1.setFile("src/test/test.c", "testy tests");
  TestMount testMount{builder1};

  auto fuse = make_shared<FakeFuse>();
  testMount.registerFakeFuse(fuse);

  auto initFuture =
      testMount.getEdenMount()
          ->startFsChannel(false)
          .thenValue([](auto&&) { XLOG(INFO, "startFsChannel() succeeded"); })
          .thenError([&](const folly::exception_wrapper& ew) {
            ADD_FAILURE() << "startFuse() failed: " << folly::exceptionStr(ew);
          });

  auto reqID = fuse->sendInitRequest();
  auto response = fuse->recvResponse();
  EXPECT_EQ(reqID, response.header.unique);
  EXPECT_EQ(0, response.header.error);
  EXPECT_EQ(
      sizeof(fuse_out_header) + sizeof(fuse_init_out), response.header.len);

  // Wait for the mount to complete
  testMount.drainServerExecutor();
  std::move(initFuture).get(kWaitTimeout);

  // Close the FakeFuse device, and ensure that the mount's FUSE completion
  // future is then signalled.
  fuse->close();

  auto fuseCompletionFuture =
      testMount.getEdenMount()->getFsChannelCompletionFuture();

  // TestMount has a manual executor, but the fuse channel thread enqueues
  // the work. Wait for the future to complete, driving the ManualExecutor
  // all the while.
  // TODO: It might be worth moving this logic into a TestMount::waitFuture
  // method.
  auto deadline = std::chrono::steady_clock::now() + kWaitTimeout;
  do {
    if (std::chrono::steady_clock::now() > deadline) {
      FAIL() << "fuse completion future not ready within timeout";
    }
    testMount.drainServerExecutor();
  } while (!fuseCompletionFuture.isReady());

  auto mountInfo = std::get<FuseChannelData>(
      std::move(fuseCompletionFuture.value()).channelInfo);

  // Since we closed the FUSE device from the "kernel" side the returned
  // MountInfo should not contain a valid FUSE device any more.
  EXPECT_FALSE(mountInfo.fd);
}

TEST(FuseTest, restrictedTreeLookupUsesAclTtl) {
  FakeTreeBuilder builder;
  builder.setFile("restricted/secret.txt", "secret content");
  builder.setDirIsRestricted("restricted");
  TestMount testMount{builder};
  auto restrictedObjectId =
      builder.getRoot()->get().find("restricted"_pc)->second.getObjectId();
  // Keep this test on the denied-placeholder path; FakeBackingStore defaults
  // checkPermission to allow.
  testMount.getBackingStore()->setCheckPermissionResult(
      restrictedObjectId, false);
  testMount.updateEdenConfig({{"acl:restricted-tree-ttl-seconds", "84"}});

  auto fuse = make_shared<FakeFuse>();
  testMount.startFuseAndWait(fuse);

  auto reqID = fuse->sendLookup(FUSE_ROOT_ID, "restricted");
  auto response = recvResponseAndDrain(testMount, fuse);

  EXPECT_EQ(reqID, response.header.unique);
  EXPECT_EQ(0, response.header.error);
  ASSERT_EQ(sizeof(fuse_entry_out), response.body.size());

  fuse_entry_out entry{};
  std::memcpy(&entry, response.body.data(), sizeof(entry));
  EXPECT_TRUE(S_ISDIR(entry.attr.mode));
  EXPECT_EQ(entry.attr.mode & 07777, 0);
  EXPECT_EQ(42, entry.attr_valid);
  EXPECT_EQ(0, entry.attr_valid_nsec);
  EXPECT_EQ(42, entry.entry_valid);
  EXPECT_EQ(0, entry.entry_valid_nsec);

  closeFuseAndWait(testMount, *fuse);
}

TEST(FuseTest, createReturnsEntryAndOpenResult) {
  TestMount testMount{FakeTreeBuilder{}};
  auto fuse = make_shared<FakeFuse>();
  testMount.startFuseAndWait(fuse);

  struct {
    fuse_create_in create;
    char name[4];
  } arg{{}, "new"};
  arg.create.mode = S_IFREG | 0644;
  auto id = fuse->sendRequest(FUSE_CREATE, FUSE_ROOT_ID, arg);
  auto response = recvResponseAndDrain(testMount, fuse);
  EXPECT_EQ(id, response.header.unique);
  ASSERT_EQ(0, response.header.error);
  ASSERT_EQ(
      sizeof(fuse_entry_out) + sizeof(fuse_open_out), response.body.size());

  fuse_entry_out entry{};
  fuse_open_out open{};
  std::memcpy(&entry, response.body.data(), sizeof(entry));
  std::memcpy(&open, response.body.data() + sizeof(entry), sizeof(open));
  auto inode = testMount.getInode("new");
  EXPECT_EQ(inode->getNodeId().get(), entry.nodeid);
  EXPECT_EQ(1u, inode->debugGetFsRefcount());
  EXPECT_EQ(0u, open.fh);
  EXPECT_EQ(FOPEN_KEEP_CACHE, open.open_flags);
  closeFuseAndWait(testMount, *fuse);
}

TEST(FuseTest, lookupTakesOneFsReference) {
  FakeTreeBuilder builder;
  builder.setFile("dir/file.txt", "contents");
  TestMount testMount{builder};
  auto fuse = make_shared<FakeFuse>();
  testMount.startFuseAndWait(fuse);

  fuse->sendLookup(FUSE_ROOT_ID, "dir");
  EXPECT_EQ(0, recvResponseAndDrain(testMount, fuse).header.error);

  // The kernel holds this reference until it sends FORGET.
  EXPECT_EQ(1u, testMount.getTreeInode("dir")->debugGetFsRefcount());
  closeFuseAndWait(testMount, *fuse);
}

TEST(FuseTest, timedOutLookupTakesNoFsReference) {
  FakeTreeBuilder builder;
  builder.setFile("dir/file.txt", "contents");
  TestMount testMount{builder, /*startReady=*/false};
  testMount.updateEdenConfig({{"fuse:request-timeout", "10ms"}});
  auto fuse = make_shared<FakeFuse>();
  testMount.startFuseAndWait(fuse);

  // Loading "dir" waits on the backing store until after the timeout.
  fuse->sendLookup(FUSE_ROOT_ID, "dir");
  EXPECT_EQ(-ETIMEDOUT, recvResponseAndDrain(testMount, fuse).header.error);
  builder.setReady("dir");
  // The lookup handler finishes now, after its request timed out.
  EXPECT_GT(testMount.drainServerExecutor(), 0u);

  // The kernel was told ETIMEDOUT and never learns this inode, so the late
  // lookup takes no reference.
  EXPECT_EQ(0u, testMount.getTreeInode("dir")->debugGetFsRefcount());
  closeFuseAndWait(testMount, *fuse);
}

// Test destroying the EdenMount object while FUSE initialization is still
// pending
TEST(FuseTest, destroyBeforeInitComplete) {
  auto builder1 = FakeTreeBuilder();
  builder1.setFile("src/main.c", "int main() { return 0; }\n");
  builder1.setFile("src/test/test.c", "testy tests");

  auto fuse = make_shared<FakeFuse>();
  auto initFuture = Future<Unit>::makeEmpty();
  {
    // Create the TestMountj
    TestMount testMount{builder1};
    testMount.registerFakeFuse(fuse);

    // Call startFuse() on the test mount.
    initFuture = testMount.getEdenMount()->startFsChannel(false);

    // Exit the scope to destroy the mount
  }

  // The initFuture() should have completed unsuccessfully.
  EXPECT_THROW_RE(
      std::move(initFuture).get(100ms),
      std::runtime_error,
      "FuseChannel for .* stopped while waiting for INIT packet");
}

// Test destroying the EdenMount object immediately after the FUSE INIT request
// has been received.  We previously had some race conditions that could cause
// problems here.
TEST(FuseTest, destroyWithInitRace) {
  auto builder1 = FakeTreeBuilder();
  builder1.setFile("src/main.c", "int main() { return 0; }\n");
  builder1.setFile("src/test/test.c", "testy tests");

  auto fuse = make_shared<FakeFuse>();
  auto initFuture = Future<Unit>::makeEmpty();
  auto completionFuture = Future<TakeoverData::MountInfo>::makeEmpty();
  {
    // Create the TestMount.
    TestMount testMount{builder1};
    testMount.registerFakeFuse(fuse);

    // Call startFuse() on the test mount.
    initFuture = testMount.getEdenMount()->startFsChannel(false);
    completionFuture = testMount.getEdenMount()->getFsChannelCompletionFuture();

    // Send the FUSE INIT request.
    auto reqID = fuse->sendInitRequest();

    // Wait to receive the INIT reply from the FuseChannel code to confirm
    // that it saw the INIT request.
    auto response = fuse->recvResponse();
    EXPECT_EQ(reqID, response.header.unique);
    EXPECT_EQ(0, response.header.error);
    EXPECT_EQ(
        sizeof(fuse_out_header) + sizeof(fuse_init_out), response.header.len);

    // Exit the scope to destroy the TestMount.
    // This will call EdenMount::destroy() to start destroying the EdenMount.
    // However, this may not complete immediately.  Previously we had a bug
    // where the ServerState object was not guaranteed to survive until the
    // EdenMount was completely destroyed in this case.
  }

  // The EdenMount code will perform processing of the FUSE_INIT request in a
  // separate thread.  It may or may not have finished processing initialization
  // before we destroyed it.
  //
  // It performs more EdenMount initialization after sending the FUSE_INIT
  // reply, so it my still have failed even though we saw the FUSE_INIT reply
  // sent back to the kernel.
  auto initFuseSuccessful = false;
  try {
    std::move(initFuture).get(250ms);
    initFuseSuccessful = true;
  } catch (const std::runtime_error& ex) {
    EXPECT_THAT(
        ex.what(),
        ::testing::ContainsRegex(
            "unable to transition mount .* to state RUNNING: "
            "expected to be in state STARTING but actually in SHUT_DOWN|DESTROYING"));
  }

  if (initFuseSuccessful) {
    // The FUSE completion future should also be signalled when the FuseChannel
    // is destroyed.
    auto mountInfo = std::get<FuseChannelData>(
        std::move(completionFuture).get(250ms).channelInfo);
    // Since we just destroyed the EdenMount and the kernel-side of the FUSE
    // channel was not stopped the returned MountInfo should contain the FUSE
    // device.
    EXPECT_TRUE(mountInfo.fd);
  }
}

#endif
