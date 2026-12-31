/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#include "eden/fs/service/EdenServer.h"

#ifndef _WIN32
#include <poll.h>
#include <sys/socket.h>
#include <unistd.h>
#endif

#include <cerrno>
#include <chrono>
#include <csignal>
#include <cstring>
#include <functional>
#include <future>
#include <memory>
#include <system_error>
#include <thread>
#include <utility>
#include <vector>

#include <fb303/ServiceData.h>
#include <folly/CancellationToken.h>
#include <folly/ExceptionWrapper.h>
#include <folly/Executor.h>
#include <folly/ScopeGuard.h>
#include <folly/io/IOBufQueue.h>
#include <folly/io/async/AsyncSocket.h>
#include <folly/io/async/EventBase.h>
#include <folly/testing/TestUtils.h>
#include <gflags/gflags.h>
#include <gtest/gtest.h>
#include <thrift/lib/cpp/transport/TTransportException.h>
#include <thrift/lib/cpp2/async/HeaderClientChannel.h>
#include <thrift/lib/cpp2/async/RocketClientChannel.h>

#include "eden/common/utils/FaultInjector.h"
#include "eden/common/utils/FileUtils.h"
#include "eden/common/utils/UnboundedQueueExecutor.h"
#include "eden/fs/config/CheckoutConfig.h"
#include "eden/fs/inodes/EdenMount.h"
#include "eden/fs/inodes/ServerState.h"
#include "eden/fs/model/RootId.h"
#include "eden/fs/nfs/MountdRpc.h"
#include "eden/fs/nfs/NfsServer.h"
#include "eden/fs/service/EdenServiceHandler.h"
#include "eden/fs/service/EdenStateDir.h"
#include "eden/fs/service/gen-cpp2/EdenServiceAsyncClient.h"
#include "eden/fs/service/gen-cpp2/StreamingEdenServiceAsyncClient.h"
#include "eden/fs/store/BackingStore.h"
#include "eden/fs/takeover/TakeoverClient.h"
#include "eden/fs/takeover/TakeoverData.h"
#include "eden/fs/testharness/FakeBackingStore.h"
#ifdef __linux__
#include "eden/fs/store/ObjectFetchContext.h"
#include "eden/fs/testharness/FakeFuse.h"
#include "eden/fs/testharness/FakePrivHelper.h"
#include "eden/fs/testharness/FakeTreeBuilder.h"
#include "eden/fs/testharness/TestMount.h"
#endif
#ifdef EDEN_HAVE_FSKIT
#include "eden/fs/config/EdenConfig.h"
#include "eden/fs/config/TomlFileConfigSource.h"
#include "eden/fs/fskit/rpc/FSKitRpcProtocol.h" // @manual
#include "eden/fs/testharness/FakeTreeBuilder.h"
#endif
#include "eden/fs/testharness/TestServer.h"
#include "eden/fs/testharness/TestServerState.h"

using namespace std::chrono_literals;
#ifdef __linux__
using namespace folly::string_piece_literals;
#endif

namespace facebook::eden {

namespace {

#ifndef _WIN32
class ScopedServerThread {
 public:
  explicit ScopedServerThread(EdenServer& server)
      : server_{server},
        exitFuture_{exitPromise_.get_future().share()},
        thread_{[this] {
          try {
            server_.serve();
            exitPromise_.set_value();
          } catch (...) {
            exitPromise_.set_exception(std::current_exception());
          }
        }} {}

  ~ScopedServerThread() {
    server_.stop();
    join();
  }

  bool waitForExit(std::chrono::milliseconds timeout) const {
    return exitFuture_.wait_for(timeout) == std::future_status::ready;
  }

  void join() {
    if (thread_.joinable()) {
      thread_.join();
    }
  }

  void throwIfServeFailed() const {
    exitFuture_.get();
  }

 private:
  EdenServer& server_;
  std::promise<void> exitPromise_;
  std::shared_future<void> exitFuture_;
  std::thread thread_;
};

std::future<TakeoverData> takeoverViaThread(
    AbsolutePathPiece socketPath,
    bool shouldThrowDuringTakeover,
    bool force = false,
    bool onlyIfIdle = false) {
  return std::async(
      std::launch::async,
      [path = AbsolutePath{socketPath},
       shouldThrowDuringTakeover,
       force,
       onlyIfIdle] {
        return takeoverMounts(
            path,
            /*takeoverReceiveTimeout=*/std::chrono::seconds{150},
            force,
            onlyIfIdle,
            shouldThrowDuringTakeover);
      });
}

void driveTakeoverSendFailureToCleanup(
    TestServer& testServer,
    EdenServer& server,
    size_t blockCount = 0) {
  // The old daemon intentionally writes takeover data to a client that has
  // already disconnected. Ignore SIGPIPE so the broken send is reported as a
  // socket exception instead of killing the test process.
  signal(SIGPIPE, SIG_IGN);

  ScopedServerThread serverThread{server};

  // Wait until the thrift server is fully initialized before attempting
  // takeover, otherwise the test races startup instead of the handoff path.
  testServer.waitUntilReady();

  auto& faultInjector = server.getServerState()->getFaultInjector();
  // Pause the old daemon after it sends the readiness ping. This lets the new
  // process reply and then disconnect before the takeover payload is sent.
  faultInjector.injectBlock("takeover", "ping_receive", blockCount);

  auto socketPath = EdenStateDir{server.getEdenDir()}.getTakeoverSocketPath();
  auto clientFuture = takeoverViaThread(
      socketPath,
      /*shouldThrowDuringTakeover=*/true);

  // Drive the server event loop until the takeover path reaches the injected
  // stall, which means mounts have already been stopped for handoff.
  bool takeoverBlocked = false;
  std::thread blockedWaiter([&] {
    takeoverBlocked = faultInjector.waitUntilBlocked("takeover", 5s);
    server.getMainEventBase()->runInEventBaseThread(
        [evb = server.getMainEventBase()] { evb->terminateLoopSoon(); });
  });
  server.getMainEventBase()->loop();
  blockedWaiter.join();

  ASSERT_TRUE(takeoverBlocked);

  // The new process now exits before takeover data transfer begins.
  bool clientSawException = false;
  try {
    (void)clientFuture.get();
  } catch (const std::exception&) {
    clientSawException = true;
  }
  ASSERT_TRUE(clientSawException);

  // Let the old daemon continue into the send path, then wait for the serve
  // loop to exit before calling performCleanup().
  faultInjector.removeFault("takeover", "ping_receive");
  faultInjector.unblock("takeover", "ping_receive");

  ASSERT_TRUE(serverThread.waitForExit(5s));
  serverThread.join();
  ASSERT_NO_THROW(serverThread.throwIfServeFailed());
}

std::unique_ptr<folly::IOBuf> buildMountdNullRpcRequest(uint32_t xid) {
  folly::IOBufQueue queue{folly::IOBufQueue::cacheChainLength()};
  folly::io::QueueAppender ser(&queue, 256);

  XdrTrait<uint32_t>::serialize(ser, 0); // fragment header placeholder
  rpc_msg_call call{
      xid,
      msg_type::CALL,
      call_body{
          kRPCVersion,
          kMountdProgNumber,
          kMountdProgVersion,
          static_cast<uint32_t>(mountProcs::null),
          opaque_auth{auth_flavor::AUTH_NONE, {}},
          opaque_auth{auth_flavor::AUTH_NONE, {}},
      },
  };
  XdrTrait<rpc_msg_call>::serialize(ser, call);

  auto len = static_cast<uint32_t>(queue.chainLength() - sizeof(uint32_t));
  auto buf = queue.move();
  const uint32_t fragmentHeader = htonl(len | 0x80000000);
  std::memcpy(buf->writableData(), &fragmentHeader, sizeof(fragmentHeader));
  return buf;
}

int connectSocket(const folly::SocketAddress& addr) {
  sockaddr_storage socketAddress{};
  auto len = addr.getAddress(&socketAddress);

  int fd = socket(addr.getFamily(), SOCK_STREAM, 0);
  if (fd == -1) {
    throw std::system_error(
        errno,
        std::generic_category(),
        "failed to create mountd client socket");
  }

  if (connect(fd, reinterpret_cast<const sockaddr*>(&socketAddress), len) !=
      0) {
    auto savedErrno = errno;
    close(fd);
    throw std::system_error(
        savedErrno, std::generic_category(), "failed to connect to mountd");
  }

  return fd;
}

bool pollForReply(int clientFd, int timeoutMs) {
  struct pollfd pfd{};
  pfd.fd = clientFd;
  pfd.events = POLLIN;
  return poll(&pfd, 1, timeoutMs) > 0 && (pfd.revents & POLLIN);
}

template <typename Predicate>
bool driveMainEventBaseUntil(
    EdenServer& server,
    Predicate&& predicate,
    std::chrono::milliseconds timeout = std::chrono::seconds{5}) {
  auto* evb = server.getMainEventBase();
  struct PollState : std::enable_shared_from_this<PollState> {
    PollState(
        folly::EventBase* evb,
        std::function<bool()> predicate,
        std::chrono::steady_clock::time_point deadline,
        std::chrono::milliseconds pollInterval)
        : evb{evb},
          predicate{std::move(predicate)},
          deadline{deadline},
          pollInterval{pollInterval} {}

    void check() {
      if (finished) {
        return;
      }
      if (predicate()) {
        reachedCondition = true;
        evb->terminateLoopSoon();
        return;
      }
      if (std::chrono::steady_clock::now() >= deadline) {
        evb->terminateLoopSoon();
        return;
      }
      auto state = this->shared_from_this();
      evb->runAfterDelay(
          [state] { state->check(); },
          static_cast<uint32_t>(pollInterval.count()));
    }

    folly::EventBase* evb;
    std::function<bool()> predicate;
    std::chrono::steady_clock::time_point deadline;
    std::chrono::milliseconds pollInterval;
    bool finished{false};
    bool reachedCondition{false};
  };

  constexpr auto kPollInterval = 10ms;
  auto state = std::make_shared<PollState>(
      evb,
      std::forward<Predicate>(predicate),
      std::chrono::steady_clock::now() + timeout,
      kPollInterval);
  evb->runInEventBaseThread([state] { state->check(); });
  evb->loop();
  state->finished = true;
  return state->reachedCondition;
}
#endif

} // namespace

class EdenServerTest : public ::testing::Test {
 protected:
  EdenServerTest() {
    GFLAGS_NAMESPACE::SetCommandLineOptionWithMode(
        "enable_fault_injection", "true", GFLAGS_NAMESPACE::SET_FLAGS_VALUE);
    testServer_ = std::make_unique<TestServer>();
  }

  TestServer& testServer() {
    return *testServer_;
  }

 private:
  std::unique_ptr<TestServer> testServer_;
};

TEST_F(EdenServerTest, StopCancelsAllActiveRequests) {
  auto& server = testServer().getServer();
  auto handler = server.getHandler();

  // Simulate active Thrift request
  folly::CancellationSource source;
  auto token = source.getToken();

  bool requestCancelled = false;
  folly::CancellationCallback callback(
      token, [&requestCancelled] { requestCancelled = true; });

  uint64_t testRequestId = 12345;
  handler->insertCancellationSource(
      testRequestId, std::move(source), "test_endpoint");

  EXPECT_FALSE(requestCancelled);
  EXPECT_EQ(handler->getActiveCancellationSourceCount(), 1);

  // Trigger server stop & cancel all active requests
  server.stop();

  // Active requests are now cancelled
  EXPECT_TRUE(requestCancelled);
  EXPECT_TRUE(token.isCancellationRequested());
}

TEST_F(EdenServerTest, StopIsIdempotent) {
  auto& server = testServer().getServer();

  // Multiple calls to stop should not crash
  server.stop();
  server.stop();
  server.stop();

  // Test passes if no crash occurs
  EXPECT_TRUE(true);
}

TEST(EdenServer, serverStateShutdownWaitsForFsChannelExecutor) {
  const auto fsChannelExecutor =
      std::make_shared<UnboundedQueueExecutor>(1, "TestFsChannel");
  auto serverState = createTestServerState(fsChannelExecutor);
  ASSERT_NE(serverState->getThreadPool().get(), fsChannelExecutor.get());

  std::promise<void> taskStartedPromise;
  auto taskStarted = taskStartedPromise.get_future();

  std::promise<void> releaseTaskPromise;
  auto releaseTask = releaseTaskPromise.get_future().share();

  fsChannelExecutor->add([taskStartedPromise = std::move(taskStartedPromise),
                          releaseTask]() mutable {
    taskStartedPromise.set_value();
    releaseTask.wait();
  });
  ASSERT_EQ(taskStarted.wait_for(5s), std::future_status::ready);

  std::promise<void> shutdownFinishedPromise;
  auto shutdownFinished = shutdownFinishedPromise.get_future();
  std::thread shutdownThread([&] {
    serverState->shutdown();
    shutdownFinishedPromise.set_value();
  });
  bool taskReleased = false;
  auto cleanup = folly::makeGuard([&] {
    if (!taskReleased) {
      releaseTaskPromise.set_value();
      taskReleased = true;
    }
    if (shutdownThread.joinable()) {
      shutdownThread.join();
    }
  });

  EXPECT_EQ(shutdownFinished.wait_for(250ms), std::future_status::timeout);

  releaseTaskPromise.set_value();
  taskReleased = true;

  EXPECT_EQ(shutdownFinished.wait_for(5s), std::future_status::ready);
}

#ifndef _WIN32
TEST_F(EdenServerTest, TakeoverSendFailureRecoversDuringCleanup) {
  auto& server = testServer().getServer();
  auto originalHandler = server.getHandler();
  ASSERT_NO_FATAL_FAILURE(
      driveTakeoverSendFailureToCleanup(testServer(), server));
  ASSERT_FALSE(server.performCleanup());
  ScopedServerThread serverThread{server};
  ASSERT_TRUE(driveMainEventBaseUntil(server, [&] {
    return server.getStatus() == EdenServer::RunState::RUNNING;
  }));
  EXPECT_NE(originalHandler, server.getHandler());
}

TEST_F(EdenServerTest, TakeoverSendFailureRecoveryReinitializesMountd) {
  TestServer::Options nfsOptions;
  nfsOptions.enableNfsServer = true;
  TestServer nfsTestServer{nfsOptions};
  auto& server = nfsTestServer.getServer();

  ASSERT_NO_FATAL_FAILURE(
      driveTakeoverSendFailureToCleanup(nfsTestServer, server));
  ASSERT_FALSE(server.performCleanup());

  ScopedServerThread serverThread{server};
  ASSERT_TRUE(driveMainEventBaseUntil(server, [&] {
    return server.getStatus() == EdenServer::RunState::RUNNING;
  }));

  std::thread recoveryEventBaseThread(
      [&server] { server.getMainEventBase()->loop(); });
  auto stopRecoveryLoop = folly::makeGuard([&] {
    server.getMainEventBase()->runInEventBaseThread(
        [&server] { server.getMainEventBase()->terminateLoopSoon(); });
    if (recoveryEventBaseThread.joinable()) {
      recoveryEventBaseThread.join();
    }
  });

  auto nfsServer = server.getServerState()->getNfsServer();
  ASSERT_TRUE(nfsServer);
  auto request = buildMountdNullRpcRequest(42);
  const auto requestBytes = request->coalesce();
  const int mountdFd = connectSocket(nfsServer->getMountdAddr());
  auto closeMountdFd = folly::makeGuard([mountdFd] { close(mountdFd); });

  ASSERT_EQ(
      static_cast<ssize_t>(requestBytes.size()),
      write(mountdFd, requestBytes.data(), requestBytes.size()));
  const auto hasReply = pollForReply(mountdFd, 1000);
  EXPECT_TRUE(hasReply)
      << "mountd should accept null RPCs after takeover recovery";

  if (hasReply) {
    uint8_t reply[256];
    EXPECT_GT(read(mountdFd, reply, sizeof(reply)), 0);
  }
}

TEST(EdenServerTakeoverTest, RefusedWhileALongRequestRunsUnlessForced) {
  GFLAGS_NAMESPACE::SetCommandLineOptionWithMode(
      "enable_fault_injection", "true", GFLAGS_NAMESPACE::SET_FLAGS_VALUE);
  TestServer::Options options;
  // No grace: any request in flight has already outlived it.
  options.takeoverRequestGrace = std::chrono::seconds{0};
  TestServer testServer{options};
  auto& server = testServer.getServer();
  auto handler = server.getHandler();
  auto socketPath = EdenStateDir{server.getEdenDir()}.getTakeoverSocketPath();

  ScopedServerThread serverThread{server};
  ASSERT_TRUE(driveMainEventBaseUntil(server, [&] {
    return server.getStatus() == EdenServer::RunState::RUNNING;
  }));

  // Simulate a Thrift request that has been running for a while.
  folly::CancellationSource source;
  auto token = source.getToken();
  handler->insertCancellationSource(
      /*requestId=*/4242, std::move(source), "globFiles");

  {
    auto clientFuture = takeoverViaThread(
        socketPath, /*shouldThrowDuringTakeover=*/false, /*force=*/false);
    ASSERT_TRUE(driveMainEventBaseUntil(server, [&] {
      return clientFuture.wait_for(0ms) == std::future_status::ready;
    }));
    EXPECT_THROW_RE(
        (void)clientFuture.get(), std::runtime_error, "refused.*globFiles");
    EXPECT_FALSE(token.isCancellationRequested());
    EXPECT_EQ(server.getStatus(), EdenServer::RunState::RUNNING);
  }

  {
    auto clientFuture = takeoverViaThread(
        socketPath, /*shouldThrowDuringTakeover=*/false, /*force=*/true);
    ASSERT_TRUE(driveMainEventBaseUntil(server, [&] {
      return clientFuture.wait_for(0ms) == std::future_status::ready;
    }));
    EXPECT_NO_THROW((void)clientFuture.get());
    EXPECT_TRUE(token.isCancellationRequested());
  }

  ASSERT_TRUE(serverThread.waitForExit(5s));
  serverThread.join();
  ASSERT_NO_THROW(serverThread.throwIfServeFailed());
  EXPECT_TRUE(server.performCleanup());
}

TEST(EdenServerTakeoverTest, RefusedAfterRecentActivityOnlyWhenAsked) {
  GFLAGS_NAMESPACE::SetCommandLineOptionWithMode(
      "enable_fault_injection", "true", GFLAGS_NAMESPACE::SET_FLAGS_VALUE);
  TestServer::Options options;
  options.takeoverRecentActivityWindow = std::chrono::minutes{10};
  TestServer testServer{options};
  auto& server = testServer.getServer();
  auto socketPath = EdenStateDir{server.getEdenDir()}.getTakeoverSocketPath();

  ScopedServerThread serverThread{server};
  ASSERT_TRUE(driveMainEventBaseUntil(server, [&] {
    return server.getStatus() == EdenServer::RunState::RUNNING;
  }));

  // A checkout just ran; nothing is in flight.
  server.noteActivity("checkOutRevision");

  {
    // A restart that asks for an idle daemon, as the restarter does, is
    // refused and names the operation.
    auto clientFuture = takeoverViaThread(
        socketPath,
        /*shouldThrowDuringTakeover=*/false,
        /*force=*/false,
        /*onlyIfIdle=*/true);
    ASSERT_TRUE(driveMainEventBaseUntil(server, [&] {
      return clientFuture.wait_for(0ms) == std::future_status::ready;
    }));
    EXPECT_THROW_RE(
        (void)clientFuture.get(),
        std::runtime_error,
        "in use recently.*checkOutRevision");
    EXPECT_EQ(server.getStatus(), EdenServer::RunState::RUNNING);
  }

  {
    // A plain graceful restart, as a person runs it, only cares about the
    // requests in flight and proceeds.
    auto clientFuture = takeoverViaThread(
        socketPath, /*shouldThrowDuringTakeover=*/false, /*force=*/false);
    ASSERT_TRUE(driveMainEventBaseUntil(server, [&] {
      return clientFuture.wait_for(0ms) == std::future_status::ready;
    }));
    EXPECT_NO_THROW((void)clientFuture.get());
  }

  ASSERT_TRUE(serverThread.waitForExit(5s));
  serverThread.join();
  ASSERT_NO_THROW(serverThread.throwIfServeFailed());
  EXPECT_TRUE(server.performCleanup());
}

namespace {

// Starts a takeover with one request in flight, and once the takeover has
// looked at the requests in flight, finishes that request and starts another
// one, which counts as arriving during the grace period. With `laterFinishes`
// the later request finishes once the takeover has polled again; otherwise it
// keeps running.
struct TakeoverWithALaterRequest {
  TakeoverWithALaterRequest(TestServer& testServer, bool laterFinishes)
      : server{testServer.getServer()},
        handler{server.getHandler()},
        socketPath{EdenStateDir{server.getEdenDir()}.getTakeoverSocketPath()},
        serverThread{server} {
    EXPECT_TRUE(driveMainEventBaseUntil(server, [&] {
      return server.getStatus() == EdenServer::RunState::RUNNING;
    }));
    handler->insertCancellationSource(
        /*requestId=*/1, std::move(earlier), "getScmStatusV2");

    auto& faultInjector = server.getServerState()->getFaultInjector();
    faultInjector.injectBlock("takeover", "wait_for_requests");
    if (laterFinishes) {
      faultInjector.injectBlock("takeover_wait", "poll");
    }
    blockedWaiter = std::thread([this, &faultInjector, laterFinishes] {
      takeoverBlocked = faultInjector.waitUntilBlocked("takeover", 5s);
      handler->insertCancellationSource(
          /*requestId=*/2, std::move(later), "globFiles");
      handler->removeCancellationSource(/*requestId=*/1);
      faultInjector.unblock("takeover", "wait_for_requests");
      if (laterFinishes) {
        // The takeover is about to poll again with the later request in
        // flight; let it finish first.
        pollBlocked = faultInjector.waitUntilBlocked("takeover_wait", 5s);
        handler->removeCancellationSource(/*requestId=*/2);
        faultInjector.unblock("takeover_wait", "poll");
      }
    });
    clientFuture = takeoverViaThread(
        socketPath, /*shouldThrowDuringTakeover=*/false, /*force=*/false);
    EXPECT_TRUE(driveMainEventBaseUntil(
        server,
        [&] { return clientFuture.wait_for(0ms) == std::future_status::ready; },
        10s));
    blockedWaiter.join();
    EXPECT_TRUE(takeoverBlocked);
  }

  EdenServer& server;
  std::shared_ptr<EdenServiceHandler> handler;
  AbsolutePath socketPath;
  ScopedServerThread serverThread;
  folly::CancellationSource earlier;
  folly::CancellationToken earlierToken{earlier.getToken()};
  folly::CancellationSource later;
  folly::CancellationToken laterToken{later.getToken()};
  std::thread blockedWaiter;
  bool takeoverBlocked{false};
  bool pollBlocked{false};
  std::future<TakeoverData> clientFuture;
};

} // namespace

TEST(EdenServerTakeoverTest, WaitsForRequestsThatArriveDuringTheGrace) {
  GFLAGS_NAMESPACE::SetCommandLineOptionWithMode(
      "enable_fault_injection", "true", GFLAGS_NAMESPACE::SET_FLAGS_VALUE);
  TestServer::Options options;
  options.takeoverRequestGrace = std::chrono::seconds{3};
  TestServer testServer{options};
  TakeoverWithALaterRequest takeover{testServer, /*laterFinishes=*/true};

  // The later request finished on its own, so the takeover went ahead and
  // cancelled nothing.
  EXPECT_TRUE(takeover.pollBlocked);
  EXPECT_NO_THROW((void)takeover.clientFuture.get());
  EXPECT_FALSE(takeover.earlierToken.isCancellationRequested());
  EXPECT_FALSE(takeover.laterToken.isCancellationRequested());

  ASSERT_TRUE(takeover.serverThread.waitForExit(5s));
  takeover.serverThread.join();
  ASSERT_NO_THROW(takeover.serverThread.throwIfServeFailed());
  EXPECT_TRUE(takeover.server.performCleanup());
}

TEST(
    EdenServerTakeoverTest,
    RefusedWhenARequestArrivingDuringTheGraceOutlivesIt) {
  GFLAGS_NAMESPACE::SetCommandLineOptionWithMode(
      "enable_fault_injection", "true", GFLAGS_NAMESPACE::SET_FLAGS_VALUE);
  TestServer::Options options;
  options.takeoverRequestGrace = std::chrono::seconds{1};
  TestServer testServer{options};
  TakeoverWithALaterRequest takeover{testServer, /*laterFinishes=*/false};

  EXPECT_THROW_RE(
      (void)takeover.clientFuture.get(),
      std::runtime_error,
      "refused.*globFiles");
  EXPECT_FALSE(takeover.laterToken.isCancellationRequested());
  EXPECT_EQ(takeover.server.getStatus(), EdenServer::RunState::RUNNING);

  // A forced takeover cancels the request and ends the server.
  auto forced = takeoverViaThread(
      takeover.socketPath,
      /*shouldThrowDuringTakeover=*/false,
      /*force=*/true);
  ASSERT_TRUE(driveMainEventBaseUntil(takeover.server, [&] {
    return forced.wait_for(0ms) == std::future_status::ready;
  }));
  EXPECT_NO_THROW((void)forced.get());
  EXPECT_TRUE(takeover.laterToken.isCancellationRequested());

  ASSERT_TRUE(takeover.serverThread.waitForExit(5s));
  takeover.serverThread.join();
  ASSERT_NO_THROW(takeover.serverThread.throwIfServeFailed());
  EXPECT_TRUE(takeover.server.performCleanup());
}

TEST(EdenServerTakeoverTest, CancelsRequestsThatArriveAfterTheGrace) {
  GFLAGS_NAMESPACE::SetCommandLineOptionWithMode(
      "enable_fault_injection", "true", GFLAGS_NAMESPACE::SET_FLAGS_VALUE);
  TestServer::Options options;
  options.takeoverRequestGrace = std::chrono::seconds{1};
  TestServer testServer{options};
  auto& server = testServer.getServer();
  auto handler = server.getHandler();
  auto socketPath = EdenStateDir{server.getEdenDir()}.getTakeoverSocketPath();

  ScopedServerThread serverThread{server};
  ASSERT_TRUE(driveMainEventBaseUntil(server, [&] {
    return server.getStatus() == EdenServer::RunState::RUNNING;
  }));

  // Nothing is in flight, so the takeover does not wait. Pause it once the
  // wait is over and start a request in that window.
  auto& faultInjector = server.getServerState()->getFaultInjector();
  faultInjector.injectBlock("takeover", "after_wait");
  folly::CancellationSource late;
  auto lateToken = late.getToken();
  bool takeoverBlocked = false;
  std::thread blockedWaiter([&] {
    takeoverBlocked = faultInjector.waitUntilBlocked("takeover", 5s);
    handler->insertCancellationSource(
        /*requestId=*/3, std::move(late), "globFiles");
    faultInjector.unblock("takeover", "after_wait");
  });

  auto clientFuture = takeoverViaThread(
      socketPath, /*shouldThrowDuringTakeover=*/false, /*force=*/false);
  ASSERT_TRUE(driveMainEventBaseUntil(
      server,
      [&] { return clientFuture.wait_for(0ms) == std::future_status::ready; },
      10s));
  blockedWaiter.join();
  EXPECT_TRUE(takeoverBlocked);
  EXPECT_NO_THROW((void)clientFuture.get());

  // Once the Thrift server has stopped and the grace period has passed again,
  // the request is cancelled rather than left to hold the stop to its
  // deadline.
  ASSERT_TRUE(driveMainEventBaseUntil(
      server, [&] { return lateToken.isCancellationRequested(); }, 10s));

  ASSERT_TRUE(serverThread.waitForExit(5s));
  serverThread.join();
  ASSERT_NO_THROW(serverThread.throwIfServeFailed());
  EXPECT_TRUE(server.performCleanup());
}

TEST(EdenServerTakeoverTest, DoesNotWaitWhenTheGracePeriodIsOff) {
  GFLAGS_NAMESPACE::SetCommandLineOptionWithMode(
      "enable_fault_injection", "true", GFLAGS_NAMESPACE::SET_FLAGS_VALUE);
  TestServer::Options options;
  options.takeoverRequestGrace = std::chrono::seconds{0};
  options.takeoverWaitsForRequests = false;
  TestServer testServer{options};
  auto& server = testServer.getServer();
  auto handler = server.getHandler();
  auto socketPath = EdenStateDir{server.getEdenDir()}.getTakeoverSocketPath();

  ScopedServerThread serverThread{server};
  ASSERT_TRUE(driveMainEventBaseUntil(server, [&] {
    return server.getStatus() == EdenServer::RunState::RUNNING;
  }));

  folly::CancellationSource source;
  auto token = source.getToken();
  handler->insertCancellationSource(
      /*requestId=*/4242, std::move(source), "globFiles");

  // With the kill switch off the takeover neither refuses nor cancels.
  auto clientFuture = takeoverViaThread(
      socketPath, /*shouldThrowDuringTakeover=*/false, /*force=*/false);
  ASSERT_TRUE(driveMainEventBaseUntil(server, [&] {
    return clientFuture.wait_for(0ms) == std::future_status::ready;
  }));
  EXPECT_NO_THROW((void)clientFuture.get());
  EXPECT_FALSE(token.isCancellationRequested());

  ASSERT_TRUE(serverThread.waitForExit(5s));
  serverThread.join();
  ASSERT_NO_THROW(serverThread.throwIfServeFailed());
  EXPECT_TRUE(server.performCleanup());
}

TEST(EdenServerTakeoverTest, WaitsForARecoveryMount) {
  GFLAGS_NAMESPACE::SetCommandLineOptionWithMode(
      "enable_fault_injection", "true", GFLAGS_NAMESPACE::SET_FLAGS_VALUE);
  TestServer::Options options;
  options.takeoverRequestGrace = std::chrono::seconds{5};
  TestServer testServer{options};
  auto& server = testServer.getServer();
  auto socketPath = EdenStateDir{server.getEdenDir()}.getTakeoverSocketPath();

  ScopedServerThread serverThread{server};
  ASSERT_TRUE(driveMainEventBaseUntil(server, [&] {
    return server.getStatus() == EdenServer::RunState::RUNNING;
  }));

  const auto mountPath = canonicalPath("/recovering");
  ASSERT_TRUE(server.beginRecoveryMount(mountPath));
  // The recovery mount finishes while the takeover waits for it.
  auto& faultInjector = server.getServerState()->getFaultInjector();
  faultInjector.injectBlock("takeover_wait", "poll");
  bool pollBlocked = false;
  std::thread blockedWaiter([&] {
    pollBlocked = faultInjector.waitUntilBlocked("takeover_wait", 5s);
    server.endRecoveryMount(mountPath);
    faultInjector.unblock("takeover_wait", "poll");
  });

  auto clientFuture = takeoverViaThread(
      socketPath, /*shouldThrowDuringTakeover=*/false, /*force=*/false);
  ASSERT_TRUE(driveMainEventBaseUntil(
      server,
      [&] { return clientFuture.wait_for(0ms) == std::future_status::ready; },
      10s));
  blockedWaiter.join();
  EXPECT_TRUE(pollBlocked);
  EXPECT_NO_THROW((void)clientFuture.get());

  ASSERT_TRUE(serverThread.waitForExit(5s));
  serverThread.join();
  ASSERT_NO_THROW(serverThread.throwIfServeFailed());
  EXPECT_TRUE(server.performCleanup());
}

TEST(EdenServerTakeoverTest, RefusedWhileARecoveryMountOutlivesTheGrace) {
  GFLAGS_NAMESPACE::SetCommandLineOptionWithMode(
      "enable_fault_injection", "true", GFLAGS_NAMESPACE::SET_FLAGS_VALUE);
  TestServer::Options options;
  options.takeoverRequestGrace = std::chrono::seconds{1};
  TestServer testServer{options};
  auto& server = testServer.getServer();
  auto socketPath = EdenStateDir{server.getEdenDir()}.getTakeoverSocketPath();

  ScopedServerThread serverThread{server};
  ASSERT_TRUE(driveMainEventBaseUntil(server, [&] {
    return server.getStatus() == EdenServer::RunState::RUNNING;
  }));

  const auto mountPath = canonicalPath("/recovering");
  ASSERT_TRUE(server.beginRecoveryMount(mountPath));
  // Forcing does not help: a mount cannot be cancelled.
  for (const bool force : {false, true}) {
    auto clientFuture = takeoverViaThread(
        socketPath, /*shouldThrowDuringTakeover=*/false, force);
    ASSERT_TRUE(driveMainEventBaseUntil(
        server,
        [&] { return clientFuture.wait_for(0ms) == std::future_status::ready; },
        10s));
    EXPECT_THROW_RE(
        (void)clientFuture.get(),
        std::runtime_error,
        "refused the graceful restart.*remounting /recovering");
    EXPECT_EQ(server.getStatus(), EdenServer::RunState::RUNNING);
  }

  // Once the recovery has mounted, a takeover goes ahead, and no recovery
  // mount can start after it.
  server.endRecoveryMount(mountPath);
  auto clientFuture = takeoverViaThread(
      socketPath, /*shouldThrowDuringTakeover=*/false, /*force=*/false);
  ASSERT_TRUE(driveMainEventBaseUntil(server, [&] {
    return clientFuture.wait_for(0ms) == std::future_status::ready;
  }));
  EXPECT_NO_THROW((void)clientFuture.get());
  EXPECT_FALSE(server.beginRecoveryMount(mountPath));

  ASSERT_TRUE(serverThread.waitForExit(5s));
  serverThread.join();
  ASSERT_NO_THROW(serverThread.throwIfServeFailed());
  EXPECT_TRUE(server.performCleanup());
}

TEST(EdenServerShutdownTest, StopsCleanlyWithAnIdleClientConnected) {
  TestServer::Options options;
  options.enableNfsServer = true;
  auto testServer = std::make_unique<TestServer>(options);
  auto& server = testServer->getServer();
  auto serverThread = std::make_unique<ScopedServerThread>(server);
  ASSERT_TRUE(driveMainEventBaseUntil(server, [&] {
    return server.getStatus() == EdenServer::RunState::RUNNING;
  }));

  // A header connection, as the Sapling clients open. The stop drains rocket
  // connections before serve() returns, but an idle header connection is left
  // alone until the server object is destroyed, so this one is still open
  // when the EdenServer goes away.
  folly::EventBase clientEventBase;
  auto socketPath = EdenStateDir{server.getEdenDir()}.getThriftSocketPath();
  apache::thrift::Client<EdenService> client{
      apache::thrift::HeaderClientChannel::newChannel(
          apache::thrift::HeaderClientChannel::WithoutRocketUpgrade{},
          folly::AsyncSocket::newSocket(
              &clientEventBase,
              folly::SocketAddress::makeFromPath(socketPath.view())))};
  EXPECT_EQ(client.sync_getPid(), getpid());

  server.stop();
  ASSERT_TRUE(serverThread->waitForExit(5s));
  ASSERT_NO_THROW(serverThread->throwIfServeFailed());
  serverThread.reset();
  ASSERT_TRUE(server.performCleanup());
  testServer.reset();

  EXPECT_THROW(
      client.sync_getPid(), apache::thrift::transport::TTransportException);
}

TEST_F(EdenServerTest, RepeatedTakeoverFailuresDoNotBreakShutdownFuture) {
  auto& server = testServer().getServer();
  auto& faultInjector = server.getServerState()->getFaultInjector();
  auto socketPath = EdenStateDir{server.getEdenDir()}.getTakeoverSocketPath();

  {
    // First reproduce the original handoff failure: the new process replies to
    // the readiness ping and then disconnects before takeover data transfer
    // completes. The daemon should recover and continue serving.
    ASSERT_NO_FATAL_FAILURE(
        driveTakeoverSendFailureToCleanup(testServer(), server, 1));
    EXPECT_FALSE(server.performCleanup());
  }

  {
    // Then trigger a second takeover failure after the server has already
    // recovered once. This exercises the path where TakeoverData has already
    // been prepared and must not leave takeoverComplete as a broken promise.
    ScopedServerThread serverThread{server};
    ASSERT_TRUE(driveMainEventBaseUntil(server, [&] {
      return server.getStatus() == EdenServer::RunState::RUNNING;
    }));

    faultInjector.injectError(
        "takeover",
        "post_prepare_data",
        folly::make_exception_wrapper<std::runtime_error>(
            "simulated takeover failure after data preparation"),
        1);

    auto clientFuture = takeoverViaThread(
        socketPath,
        /*shouldThrowDuringTakeover=*/false);

    ASSERT_TRUE(driveMainEventBaseUntil(server, [&] {
      return clientFuture.wait_for(0ms) == std::future_status::ready;
    }));

    bool clientSawException = false;
    try {
      (void)clientFuture.get();
    } catch (const std::exception&) {
      clientSawException = true;
    }
    ASSERT_TRUE(clientSawException);

    ASSERT_TRUE(serverThread.waitForExit(5s));
    serverThread.join();
    ASSERT_NO_THROW(serverThread.throwIfServeFailed());
    EXPECT_FALSE(server.performCleanup());
  }

  {
    // Finally verify the daemon is still healthy enough to restart cleanly
    // after both failed takeover attempts.
    ScopedServerThread serverThread{server};
    ASSERT_TRUE(driveMainEventBaseUntil(server, [&] {
      return server.getStatus() == EdenServer::RunState::RUNNING;
    }));

    server.stop();
    ASSERT_TRUE(serverThread.waitForExit(5s));
    serverThread.join();
    ASSERT_NO_THROW(serverThread.throwIfServeFailed());
    EXPECT_TRUE(server.performCleanup());
  }
}
#endif

#ifdef __linux__
TEST_F(EdenServerTest, GarbageCollectionReportsBusyWhileInhibited) {
  auto& server = testServer().getServer();
  TestMount mount{FakeTreeBuilder{}};
  auto inhibitor = mount.getEdenMount()->stealInodeGCLease();

  auto gc = server.garbageCollectInodes(
      *mount.getEdenMount(),
      mount.getRootInode(),
      std::chrono::system_clock::now(),
      ObjectFetchContext::getNullContext(),
      /*pressureBased=*/false);
  try {
    std::move(gc).get(10s);
    FAIL() << "expected inode GC admission to fail";
  } catch (const EdenError& error) {
    EXPECT_EQ(EBUSY, *error.errorCode());
  }
}
#endif

TEST_F(EdenServerTest, StopAllGarbageCollectionsDoesNotPoisonFutureGC) {
  auto& server = testServer().getServer();
#ifdef __linux__
  FakeTreeBuilder builder;
  builder.setFile("hello", "world");
  TestMount mount{builder};
  // The function argument is the snapshot for this GC run, even if reloadable
  // config has changed since the run was scheduled.
  mount.updateEdenConfig({{"experimental:enable-pressure-based-gc", "false"}});

  auto fuse = std::make_shared<FakeFuse>();
  mount.startFuseAndWait(fuse);

  auto entry =
      mount.getDispatcher()
          ->lookup(
              0, kRootNodeId, "hello"_pc, ObjectFetchContext::getNullContext())
          .get(0ms);
  ASSERT_NE(0, entry.nodeid);

  EXPECT_TRUE(server.stopAllGarbageCollections(
      /*maxRetries=*/0, /*retryInterval=*/std::chrono::seconds{0}));

  auto numInvalidated = server
                            .garbageCollectInodes(
                                *mount.getEdenMount(),
                                mount.getRootInode(),
                                std::chrono::system_clock::now() + 1h,
                                ObjectFetchContext::getNullContext(),
                                /*pressureBased=*/true)
                            .get(10s);
  EXPECT_GT(numInvalidated, 0u);

  mount.getEdenMount()->flushInvalidations().get(10s);
  fuse->close();
  mount.getEdenMount()->getFsChannelCompletionFuture().within(10s).getVia(
      mount.getServerExecutor().get());
#else
  EXPECT_TRUE(server.stopAllGarbageCollections(
      /*maxRetries=*/0, /*retryInterval=*/std::chrono::seconds{0}));
#endif
}

TEST_F(EdenServerTest, StopAllGarbageCollectionsWithStoppedEventBase) {
  auto& server = testServer().getServer();
  server.stop();

  ASSERT_EQ(EdenServer::RunState::SHUTTING_DOWN, server.getStatus());
  ASSERT_FALSE(server.getMainEventBase()->isRunning());
  EXPECT_TRUE(server.stopAllGarbageCollections(
      /*maxRetries=*/0, /*retryInterval=*/std::chrono::seconds{0}));
}

TEST_F(
    EdenServerTest,
    StopAllGarbageCollectionsFromWorkerWaitsForStoppedEventBase) {
  auto& server = testServer().getServer();
  server.stop();

  ASSERT_FALSE(server.getMainEventBase()->isRunning());
  auto stopResult = std::async(std::launch::async, [&server] {
    return server.stopAllGarbageCollections(
        /*maxRetries=*/0, /*retryInterval=*/std::chrono::seconds{0});
  });

  ASSERT_EQ(std::future_status::timeout, stopResult.wait_for(1s));
  server.getMainEventBase()->loopOnce();
  ASSERT_EQ(std::future_status::ready, stopResult.wait_for(5s));
  EXPECT_TRUE(stopResult.get());
}

#if defined(__linux__) || defined(EDEN_HAVE_FSKIT)
namespace {

class SingleBackingStoreFactory : public BackingStoreFactory {
 public:
  explicit SingleBackingStoreFactory(std::shared_ptr<BackingStore> store)
      : store_{std::move(store)} {}

  std::shared_ptr<BackingStore> createBackingStore(
      BackingStoreType,
      const CreateParams&) override {
    return store_;
  }

 private:
  std::shared_ptr<BackingStore> store_;
};

} // namespace
#endif

#ifdef __linux__
namespace {

// A checkout mounted at <dir>/mount, read from the client directory
// <dir>/client, which this creates along with the mount point.
std::unique_ptr<CheckoutConfig> createCheckoutConfig(AbsolutePathPiece dir) {
  auto clientDir = dir + "client"_pc;
  ensureDirectoryExists(clientDir + "local"_pc);
  auto mountPath = dir + "mount"_pc;
  ensureDirectoryExists(mountPath);
  writeFile(
      clientDir + "config.toml"_pc,
      folly::ByteRange{folly::StringPiece{
          "[repository]\npath = \"/repo\"\ntype = \"hg\"\n"}})
      .value();
  return CheckoutConfig::loadFromClientDirectory(mountPath, clientDir);
}

} // namespace

// A server that can mount a checkout over a FakeFuse through EdenServer::mount,
// so the mount runs the production shutdown path from the FsChannel through
// mountFinished() to performCleanup().
class EdenServerMountTest : public ::testing::Test {
 protected:
  EdenServerMountTest() {
    GFLAGS_NAMESPACE::SetCommandLineOptionWithMode(
        "enable_fault_injection", "true", GFLAGS_NAMESPACE::SET_FLAGS_VALUE);
    FakeTreeBuilder builder;
    builder.setFile("hello", "world\n");
    backingStore_->putCommit(kCommit, builder.finalize(backingStore_, true))
        ->setReady();
    TestServer::Options options;
    options.backingStoreFactory = &factory_;
    testServer_ = std::make_unique<TestServer>(options);
  }

  TestServer& testServer() {
    return *testServer_;
  }

  folly::Future<std::shared_ptr<EdenMount>> startTakeover(
      std::unique_ptr<CheckoutConfig> config,
      FakeFuse& device) {
    fuse_init_out connInfo = {};
    connInfo.major = FUSE_KERNEL_VERSION;
    connInfo.minor = FUSE_KERNEL_MINOR_VERSION;
    connInfo.max_write = 256 * 4096;
    TakeoverData::MountInfo takeover{
        config->getMountPath(),
        config->getClientDirectory(),
        FuseChannelData{device.start(), connInfo},
        SerializedInodeMap{}};

    auto& server = testServer_->getServer();
    return server
        .mount(
            std::move(config),
            /*readOnly=*/false,
            [](auto) {},
            std::move(takeover))
        .semi()
        .via(server.getServerState()->getThreadPool().get());
  }

  // Compare the registrations themselves. A different checkout can
  // register a counter under the same name.
  static auto mountCounters() {
    auto counters = fb303::ServiceData::getRef().getDynamicCounters();
    return std::vector{
        counters->getCallback("inodemap.mount.loaded"),
        counters->getCallback("journal.mount.count"),
        counters->getCallback("fuse.mount.live_requests.count"),
        counters->getCallback("fuse.mount.pending_requests.count")};
  }

  // The checkout's config, read from its client directory; the first call
  // creates the client directory and the mount point.
  std::unique_ptr<CheckoutConfig> checkoutConfig() {
    auto config = createCheckoutConfig(testServer_->getTmpDir());
    mountPath_ = config->getMountPath();
    config->setCheckedOutCommit(kCommit);
    return config;
  }

  std::unique_ptr<CheckoutConfig> prepareFuseMount() {
    auto config = checkoutConfig();
    auto* privHelper = dynamic_cast<FakePrivHelper*>(
        testServer_->getServer().getServerState()->getPrivHelper());
    privHelper->registerMount(mountPath_, fuse_);
    return config;
  }

  folly::Future<std::shared_ptr<EdenMount>> startMount() {
    auto& server = testServer_->getServer();
    auto config = prepareFuseMount();

    // The mount's ImmediateFuture defers its work until it is driven; run it
    // on the server's pool so the FUSE handshake can happen meanwhile.
    return server.mount(std::move(config), /*readOnly=*/false)
        .semi()
        .via(server.getServerState()->getThreadPool().get());
  }

  std::shared_ptr<EdenMount> mountCheckout() {
    auto mountFuture = startMount();
    waitForFuseInit();
    return std::move(mountFuture).get(10s);
  }

  void waitForFuseDevice() {
    auto deadline = std::chrono::steady_clock::now() + 10s;
    while (!fuse_->isStarted()) {
      if (std::chrono::steady_clock::now() > deadline) {
        throw std::runtime_error("the mount never opened its FUSE device");
      }
      std::this_thread::sleep_for(10ms);
    }
  }

  void waitForFuseInit() {
    // The mount opens the FUSE device partway through its start; answer the
    // FUSE_INIT it then sends, as the kernel would.
    waitForFuseDevice();
    fuse_->sendInitRequest();
    fuse_->recvResponse();
  }

  const AbsolutePath& mountPath() const {
    return mountPath_;
  }

  std::shared_ptr<FakeBackingStore> backingStore_{
      std::make_shared<FakeBackingStore>()};
  std::shared_ptr<FakeFuse> fuse_{std::make_shared<FakeFuse>()};

  void checkFailedInitCounters(bool healthyFirst);

 private:
  static inline const RootId kCommit{"1"};
  SingleBackingStoreFactory factory_{backingStore_};
  std::unique_ptr<TestServer> testServer_;
  AbsolutePath mountPath_;
};

TEST_F(EdenServerMountTest, ClientRequestInfoReachesRootAndFuseRead) {
  auto& server = testServer().getServer();
  ScopedServerThread serverThread{server};
  testServer().waitUntilReady();
  folly::EventBase clientEventBase;
  auto socketPath = EdenStateDir{server.getEdenDir()}.getThriftSocketPath();
  apache::thrift::Client<EdenService> client{
      apache::thrift::HeaderClientChannel::newChannel(
          apache::thrift::HeaderClientChannel::WithoutRocketUpgrade{},
          folly::AsyncSocket::newSocket(
              &clientEventBase,
              folly::SocketAddress::makeFromPath(socketPath.view())))};
  auto config = prepareFuseMount();
  backingStore_->startRecordingFetchContexts();
  MountArgument args;
  args.mountPoint() = mountPath().asString();
  args.edenClientPath() = config->getClientDirectory().asString();
  auto& cri = args.cri().ensure();
  cri.correlator() = "caf-id";
  cri.entry_point() = "casfs";
  auto init = std::async(std::launch::async, [this] { waitForFuseInit(); });
  client.sync_mount(args);
  init.get();

  auto rootContext = backingStore_->takeLastFetchContext();
  std::weak_ptr<EdenMount> mount =
      server.getMount(mountPath()).getEdenMountPtr();

  fuse_->sendLookup(FUSE_ROOT_ID, "hello");
  auto lookup = fuse_->recvResponse();
  ASSERT_EQ(0, lookup.header.error);
  ASSERT_EQ(sizeof(fuse_entry_out), lookup.body.size());
  fuse_entry_out entry{};
  std::memcpy(&entry, lookup.body.data(), sizeof(entry));
  fuse_read_in read{};
  read.size = 6;
  fuse_->sendRequest(FUSE_READ, entry.nodeid, read);
  EXPECT_EQ(0, fuse_->recvResponse().header.error);
  auto readContext = backingStore_->takeLastFetchContext();

  server.unmount(mountPath(), UnmountOptions{})
      .via(server.getMainEventBase())
      .getVia(server.getMainEventBase());
  ASSERT_TRUE(driveMainEventBaseUntil(server, [&] { return mount.expired(); }));
  const ObjectFetchContext::RequestInfo expected{
      {ObjectFetchContext::kClientCorrelator, "caf-id"},
      {ObjectFetchContext::kClientEntryPoint, "casfs"}};
  for (const auto* context : {rootContext.get(), readContext.get()}) {
    ASSERT_NE(nullptr, context);
    ASSERT_NE(nullptr, context->getRequestInfo());
    EXPECT_EQ(expected, *context->getRequestInfo());
  }
  EXPECT_EQ("FUSE_READ", readContext->getCauseDetail());
}

// `eden rm` unmounts a checkout, and `eden stop` arrives while the mount is
// still shutting down: performCleanup() finds the mount in mountPoints_ and
// waits on its unmount promise.
TEST_F(EdenServerMountTest, StopWhileAMountIsShuttingDown) {
  auto& server = testServer().getServer();
  ScopedServerThread serverThread{server};
  ASSERT_TRUE(driveMainEventBaseUntil(server, [&] {
    return server.getStatus() == EdenServer::RunState::RUNNING;
  }));
  auto mount = mountCheckout();

  // Hold the mount in SHUTTING_DOWN: its shutdown has started, and the
  // continuation that erases it from mountPoints_ has not run.
  auto& faultInjector = server.getServerState()->getFaultInjector();
  faultInjector.injectBlock("mountShutdown", ".*");
  auto unmountFuture = server.unmount(mountPath(), UnmountOptions{});
  ASSERT_TRUE(driveMainEventBaseUntil(
      server, [&] { return mount->getState() == MountState::SHUTTING_DOWN; }));
  ASSERT_TRUE(faultInjector.waitUntilBlocked("mountShutdown", 5s));

  server.stop();
  ASSERT_TRUE(serverThread.waitForExit(5s));
  serverThread.join();
  ASSERT_NO_THROW(serverThread.throwIfServeFailed());
  faultInjector.removeFault("mountShutdown", ".*");
  faultInjector.unblock("mountShutdown", ".*");

  // unmountAll() waits on the same promise the shutdown's continuation
  // fulfills, so the stop waits for the shutdown and exits cleanly.
  EXPECT_TRUE(server.performCleanup());
  EXPECT_NO_THROW(std::move(unmountFuture).get(1s));
}

// A FUSE handshake that fails completes the mount's start on the FUSE init
// worker. The handlers in EdenServer::mount() hold the mount, and once the
// cleanup on the main event base has taken it out of mountPoints_, they hold
// the last reference. A FuseChannel cannot be destroyed on its own worker, so
// those handlers must not finish there.
TEST_F(EdenServerMountTest, FailedStartReleasesTheMountOffItsFuseWorker) {
  auto& server = testServer().getServer();
  auto& faultInjector = server.getServerState()->getFaultInjector();
  faultInjector.injectBlock("mountStartFailed", ".*");
  // The device opens before the worker starts. Closing it then could
  // complete INIT before the error handler is attached to its future.
  faultInjector.injectBlock("test", "attached", 1);
  auto attached = faultInjector.checkAsync("test", "attached").semi();
  faultInjector.injectUnblock(
      "mountStartHandlersAttached", ".*", "test", "attached", 1);

  auto mountFuture = startMount();
  std::move(attached).get(10s);
  waitForFuseDevice();
  std::weak_ptr<EdenMount> weakMount;
  {
    auto mounts = server.getAllMountPoints();
    ASSERT_EQ(1, mounts.size());
    weakMount = mounts[0];
  }
  // The device closes before FUSE_INIT, as when the mount point is unmounted
  // during the handshake.
  fuse_->close();
  // The handler waits at the fault after mountFinished(), until the cleanup
  // that mountFinished() started has run on the main event base.
  ASSERT_TRUE(driveMainEventBaseUntil(server, [&] {
    return faultInjector.waitUntilBlocked("mountStartFailed", 0ms) &&
        server.getAllMountPoints().empty();
  }));
  EXPECT_FALSE(weakMount.expired());
  faultInjector.removeFault("mountStartFailed", ".*");
  faultInjector.unblock("mountStartFailed", ".*");

  EXPECT_THROW_RE(
      std::move(mountFuture).get(10s),
      std::runtime_error,
      "unmounted before we received the INIT packet");
  EXPECT_TRUE(weakMount.expired());
}

void EdenServerMountTest::checkFailedInitCounters(bool healthyFirst) {
  auto& server = testServer().getServer();
  auto running = healthyFirst ? mountCheckout() : nullptr;
  auto registered = mountCounters();

  // Both checkouts use the basename "mount" for all their counters.
  auto config = createCheckoutConfig(testServer().getTmpDir() + "other"_pc);
  config->setCheckedOutCommit(kCommit);
  auto other = std::make_shared<FakeFuse>();
  auto* helper =
      dynamic_cast<FakePrivHelper*>(server.getServerState()->getPrivHelper());
  helper->registerMount(config->getMountPath(), other);
  auto failed = server.mount(std::move(config), /*readOnly=*/false)
                    .semi()
                    .via(server.getServerState()->getThreadPool().get());
  ASSERT_TRUE(
      driveMainEventBaseUntil(server, [&] { return other->isStarted(); }));

  if (healthyFirst) {
    EXPECT_EQ(registered, mountCounters());
  } else {
    running = mountCheckout();
    registered = mountCounters();
  }
  for (const auto& counter : registered) {
    ASSERT_NE(nullptr, counter);
  }

  other->close();
  ASSERT_TRUE(driveMainEventBaseUntil(server, [&] {
    return failed.isReady() && server.getAllMountPoints().size() == 1;
  }));
  EXPECT_THROW_RE(
      std::move(failed).get(),
      std::runtime_error,
      "unmounted before we received the INIT packet");
  EXPECT_EQ(MountState::RUNNING, running->getState());
  EXPECT_EQ(registered, mountCounters());

  server.unmount(mountPath(), UnmountOptions{})
      .via(server.getMainEventBase())
      .getVia(server.getMainEventBase());
}

TEST_F(EdenServerMountTest, FailedInitPreservesOtherMountsCounters) {
  checkFailedInitCounters(/*healthyFirst=*/false);
}

TEST_F(EdenServerMountTest, PendingInitDoesNotReplaceRunningMountsCounters) {
  checkFailedInitCounters(/*healthyFirst=*/true);
}

TEST_F(EdenServerMountTest, FailedInitializeReleasesTheMount) {
  auto& server = testServer().getServer();
  auto& faultInjector = server.getServerState()->getFaultInjector();
  faultInjector.injectError(
      "mount",
      ".*",
      folly::make_exception_wrapper<std::runtime_error>("init failed"),
      1);
  faultInjector.injectBlock("mountShutdown", ".*");

  auto mountFuture = server.mount(checkoutConfig(), /*readOnly=*/false)
                         .semi()
                         .via(server.getServerState()->getThreadPool().get());
  ASSERT_TRUE(driveMainEventBaseUntil(server, [&] {
    return faultInjector.waitUntilBlocked("mountShutdown", 0ms);
  }));
  std::weak_ptr<EdenMount> weakMount;
  {
    auto mounts = server.getAllMountPoints();
    ASSERT_EQ(1, mounts.size());
    weakMount = mounts[0];
  }
  faultInjector.removeFault("mountShutdown", ".*");
  faultInjector.unblock("mountShutdown", ".*");

  EXPECT_THROW_RE(
      std::move(mountFuture).get(10s), std::runtime_error, "init failed");
  ASSERT_TRUE(driveMainEventBaseUntil(
      server, [&] { return server.getAllMountPoints().empty(); }));
  EXPECT_TRUE(weakMount.expired());
}

// During takeover, the FUSE channel starts serving before privhelper's
// takeoverStartup() runs. If takeoverStartup() fails, the channel must stop
// and complete before mountFinished() tears down and releases the mount.
TEST_F(
    EdenServerMountTest,
    FailedTakeoverStartupStopsChannelAndReleasesTheMount) {
  auto& server = testServer().getServer();
  auto& faultInjector = server.getServerState()->getFaultInjector();
  faultInjector.injectBlock("mountShutdown", ".*");

  auto mountFuture = startTakeover(checkoutConfig(), *fuse_);
  ASSERT_TRUE(driveMainEventBaseUntil(server, [&] {
    return faultInjector.waitUntilBlocked("mountShutdown", 0ms);
  }));
  std::weak_ptr<EdenMount> weakMount;
  {
    auto mounts = server.getAllMountPoints();
    ASSERT_EQ(1, mounts.size());
    weakMount = mounts[0];
    EXPECT_TRUE(mounts[0]->getFsChannelStop().has_value());
    EXPECT_EQ("mount_failed", server.getCheckoutStopReason(mountPath()));
  }
  faultInjector.removeFault("mountShutdown", ".*");
  faultInjector.unblock("mountShutdown", ".*");

  EXPECT_THROW_RE(
      std::move(mountFuture).get(10s),
      std::runtime_error,
      "takeoverStartup\\(\\) not implemented");
  ASSERT_TRUE(driveMainEventBaseUntil(server, [&] {
    return server.getAllMountPoints().empty() && weakMount.expired();
  }));
}

TEST_F(EdenServerMountTest, FailedTakeoverPreservesOtherMountsCounters) {
  auto& server = testServer().getServer();
  auto running = mountCheckout();
  auto registered = mountCounters();
  for (const auto& counter : registered) {
    ASSERT_NE(nullptr, counter);
  }

  auto config = createCheckoutConfig(testServer().getTmpDir() + "other"_pc);
  config->setCheckedOutCommit(running->getWorkingCopyParent());
  FakeFuse other;
  auto failed = startTakeover(std::move(config), other);
  ASSERT_TRUE(driveMainEventBaseUntil(server, [&] {
    return failed.isReady() && server.getAllMountPoints().size() == 1;
  }));
  EXPECT_THROW_RE(
      std::move(failed).get(),
      std::runtime_error,
      "takeoverStartup\\(\\) not implemented");
  EXPECT_EQ(MountState::RUNNING, running->getState());
  EXPECT_EQ(registered, mountCounters());

  server.unmount(mountPath(), UnmountOptions{})
      .via(server.getMainEventBase())
      .getVia(server.getMainEventBase());
}

// Unmount recovery remounts a checkout that config.json lists and
// mountPoints_ does not, unless the intentional-unmount marker is set, so
// addToMountPoints() clears the marker once the mount is in mountPoints_. A
// mount that fails before that point, here because the path is already
// mounted, leaves the marker alone.
TEST_F(EdenServerMountTest, RefusedMountLeavesTheIntentionalMarker) {
  auto& server = testServer().getServer();
  auto mount = mountCheckout();
  mount->getCheckoutConfig()->setIntentionallyUnmountedFlag();

  EXPECT_THROW_RE(
      (void)server.mount(checkoutConfig(), /*readOnly=*/false),
      EdenError,
      "already mounted");
  EXPECT_TRUE(mount->getCheckoutConfig()->isIntentionallyUnmounted());
  EXPECT_EQ(MountState::RUNNING, mount->getState());
}

// A mount refused because the path is already mounted records no stop: the
// checkout is still served.
TEST_F(EdenServerMountTest, RefusedMountRecordsNoStop) {
  auto& server = testServer().getServer();
  auto mount = mountCheckout();

  EXPECT_THROW_RE(
      (void)server.mount(checkoutConfig(), /*readOnly=*/false),
      EdenError,
      "already mounted");
  EXPECT_EQ("", server.getCheckoutStopReason(mountPath()));
}

// A mount that fails before it is in mountPoints_ never reaches
// mountFinished(), so mount() records the stop itself. The health check then
// reports the checkout as mount_failed rather than as not mounted since the
// daemon started.
TEST(EdenServerMountFailureTest, FailureBeforeRegistrationRecordsTheStop) {
  // The default TestServer cannot create a backing store.
  TestServer testServer;
  auto& server = testServer.getServer();
  auto config = createCheckoutConfig(testServer.getTmpDir());
  const auto mountPath = config->getMountPath();

  EXPECT_THROW_RE(
      (void)server.mount(std::move(config), /*readOnly=*/false),
      std::logic_error,
      "no BackingStores");
  EXPECT_EQ("mount_failed", server.getCheckoutStopReason(mountPath));
}

// An unmount that finds the mount right after its registration writes the
// marker and cancels the start. The clear runs under the mountPoints_ lock
// that unmount() takes to find the entry, so it cannot run after that
// unmount's write: the marker survives the cancelled start, and unmount
// recovery leaves the checkout alone.
TEST_F(EdenServerMountTest, UnmountDuringMountStartKeepsItsMarker) {
  auto& server = testServer().getServer();
  auto& faultInjector = server.getServerState()->getFaultInjector();
  faultInjector.injectBlock("mountRegistered", ".*");
  auto config = checkoutConfig();
  // The same client directory, to read the marker from.
  auto checkout = checkoutConfig();

  // mount() blocks at the fault until the unmount below has found the entry.
  auto mountFuture = folly::Future<std::shared_ptr<EdenMount>>::makeEmpty();
  std::thread mounter([&] {
    mountFuture = server.mount(std::move(config), /*readOnly=*/false)
                      .semi()
                      .via(server.getServerState()->getThreadPool().get());
  });
  ASSERT_TRUE(faultInjector.waitUntilBlocked("mountRegistered", 5s));
  auto unmountFuture = server.unmount(mountPath(), UnmountOptions{});
  EXPECT_TRUE(checkout->isIntentionallyUnmounted());
  faultInjector.removeFault("mountRegistered", ".*");
  faultInjector.unblock("mountRegistered", ".*");
  mounter.join();

  // The cancelled start is torn down on the main event base.
  ASSERT_TRUE(
      driveMainEventBaseUntil(server, [&] { return mountFuture.isReady(); }));
  EXPECT_THROW(std::move(mountFuture).get(), EdenMountCancelled);
  std::move(unmountFuture)
      .via(server.getMainEventBase())
      .getVia(server.getMainEventBase());
  EXPECT_TRUE(checkout->isIntentionallyUnmounted());
  EXPECT_TRUE(server.getAllMountPoints().empty());
}

TEST_F(EdenServerMountTest, FailedUnmountClearsIntentionalMarker) {
  auto& server = testServer().getServer();
  auto mount = mountCheckout();
  server.getServerState()->getFaultInjector().injectError(
      "unmount",
      ".*",
      folly::make_exception_wrapper<std::runtime_error>("unmount failed"),
      1);

  EXPECT_THROW_RE(
      server.unmount(mountPath(), UnmountOptions{})
          .via(server.getMainEventBase())
          .getVia(server.getMainEventBase()),
      std::runtime_error,
      "unmount failed");
  EXPECT_FALSE(mount->getCheckoutConfig()->isIntentionallyUnmounted());
  EXPECT_EQ(MountState::RUNNING, mount->getState());
}

TEST_F(EdenServerMountTest, DroppedUnmountCallbackDoesNotReschedule) {
  class DroppingExecutor : public folly::Executor {
   public:
    void add(folly::Func task) override {
      if (stopped) {
        ++addedAfterStop;
      } else {
        tasks.push_back(std::move(task));
      }
    }

    void drain() {
      while (!tasks.empty()) {
        auto ready = std::move(tasks);
        tasks.clear();
        for (auto& task : ready) {
          task();
        }
      }
    }

    void stop() {
      stopped = true;
      tasks.clear();
    }

    bool stopped{false};
    size_t addedAfterStop{0};
    std::vector<folly::Func> tasks;
  } executor;

  auto& server = testServer().getServer();
  auto mount = mountCheckout();
  auto& faultInjector = server.getServerState()->getFaultInjector();
  faultInjector.injectBlock("mountShutdown", ".*");
  auto unmount = server.unmount(mountPath(), UnmountOptions{}).via(&executor);
  executor.drain();
  ASSERT_TRUE(driveMainEventBaseUntil(
      server, [&] { return mount->getState() == MountState::SHUTTING_DOWN; }));
  ASSERT_TRUE(faultInjector.waitUntilBlocked("mountShutdown", 5s));

  faultInjector.removeFault("mountShutdown", ".*");
  faultInjector.unblock("mountShutdown", ".*");
  ASSERT_TRUE(driveMainEventBaseUntil(
      server, [&] { return server.getAllMountPoints().empty(); }));
  EXPECT_TRUE(unmount.isReady());

  // A stopped pool discards queued callbacks rather than executing them.
  // Destroying one must not enqueue another callback onto that same pool.
  executor.stop();
  EXPECT_EQ(0, executor.addedAfterStop);
  ASSERT_TRUE(unmount.isReady());
  EXPECT_NO_THROW(std::move(unmount).get());
}
#endif

#ifdef EDEN_HAVE_FSKIT
class EdenServerFsKitTest : public ::testing::Test {
 protected:
  EdenServerFsKitTest() {
    GFLAGS_NAMESPACE::SetCommandLineOptionWithMode(
        "enable_fault_injection", "true", GFLAGS_NAMESPACE::SET_FLAGS_VALUE);
    FakeTreeBuilder builder;
    builder.setFile("hello", "world\n");
    backingStore_->putCommit(kCommit, builder.finalize(backingStore_, true))
        ->setReady();
    auto configPath = canonicalPath(configDir_.path().string()) + "edenrc"_pc;
    writeFile(
        configPath,
        folly::ByteRange{folly::StringPiece{"[fskit]\nenable = true\n"}})
        .value();
    TestServer::Options options;
    options.backingStoreFactory = &factory_;
    options.configSources =
        EdenConfig::SourceVector{std::make_shared<TomlFileConfigSource>(
            configPath, ConfigSourceType::UserConfig)};
    testServer_ = std::make_unique<TestServer>(options);
  }

  TestServer& testServer() {
    return *testServer_;
  }

  std::unique_ptr<CheckoutConfig> checkoutConfig(
      PathComponentPiece name = "mount"_pc,
      std::string_view protocol = "fskit") {
    auto dir = testServer_->getTmpDir() + name;
    auto clientDir = dir + "client"_pc;
    ensureDirectoryExists(clientDir + "local"_pc);
    auto mountPath = dir + "checkout"_pc;
    ensureDirectoryExists(mountPath);
    const auto contents = fmt::format(
        "[repository]\npath = \"/repo\"\ntype = \"hg\"\nprotocol = \"{}\"\n",
        protocol);
    writeFile(
        clientDir + "config.toml"_pc,
        folly::ByteRange{folly::StringPiece{contents}})
        .value();
    auto config = CheckoutConfig::loadFromClientDirectory(mountPath, clientDir);
    config->setCheckedOutCommit(kCommit);
    mountPath_ = mountPath;
    return config;
  }

  // Restores a checkout as a graceful restart does, which needs no extension.
  // Returns the extension's end of the socket.
  folly::File mountRunning(PathComponentPiece name = "mount"_pc) {
    int fds[2];
    folly::checkUnixError(::socketpair(AF_UNIX, SOCK_STREAM, 0, fds));
    folly::File peer{fds[1], /*ownsFd=*/true};
    auto config = checkoutConfig(name);
    TakeoverData::MountInfo info{
        config->getMountPath(),
        config->getClientDirectory(),
        FSKitChannelData{
            .fd = folly::File{fds[0], /*ownsFd=*/true},
            .protocolVersion = fskit::rpc::kProtocolVersion,
            .features = fskit::rpc::kFeatureInvalidationAcks,
            .limits =
                {fskit::rpc::kMaximumFrameBytes,
                 fskit::rpc::kMaximumReadBytes,
                 fskit::rpc::kMaximumWriteBytes}},
        SerializedInodeMap{}};
    auto& server = testServer_->getServer();
    auto mount = server
                     .mount(
                         std::move(config),
                         /*readOnly=*/false,
                         [](auto) {},
                         std::move(info))
                     .semi()
                     .via(server.getServerState()->getThreadPool().get());
    EXPECT_TRUE(
        driveMainEventBaseUntil(server, [&] { return mount.isReady(); }));
    EXPECT_EQ(MountState::RUNNING, std::move(mount).get()->getState());
    return peer;
  }

  const AbsolutePath& mountPath() const {
    return mountPath_;
  }

 private:
  static inline const RootId kCommit{"1"};

  folly::test::TemporaryDirectory configDir_;
  std::shared_ptr<FakeBackingStore> backingStore_{
      std::make_shared<FakeBackingStore>()};
  SingleBackingStoreFactory factory_{backingStore_};
  std::unique_ptr<TestServer> testServer_;
  AbsolutePath mountPath_;
};

TEST_F(EdenServerFsKitTest, TracingIsRefused) {
  auto& server = testServer().getServer();
  ScopedServerThread serverThread{server};
  ASSERT_TRUE(driveMainEventBaseUntil(server, [&] {
    return server.getStatus() == EdenServer::RunState::RUNNING;
  }));
  auto peer = mountRunning();

  folly::EventBase clientEventBase;
  auto socketPath = EdenStateDir{server.getEdenDir()}.getThriftSocketPath();
  apache::thrift::Client<StreamingEdenService> client{
      apache::thrift::RocketClientChannel::newChannel(
          folly::AsyncSocket::newSocket(
              &clientEventBase,
              folly::SocketAddress::makeFromPath(socketPath.view())))};
  try {
    (void)client
        .semifuture_traceFsEvents(
            mountPath().asString(), /*eventCategoryMask=*/0)
        .via(&clientEventBase)
        .getVia(&clientEventBase);
    ADD_FAILURE() << "tracing started";
  } catch (const EdenError& error) {
    EXPECT_EQ(ENOTSUP, error.errorCode().value_or(0));
    EXPECT_EQ(EdenErrorType::POSIX_ERROR, *error.errorType());
  } catch (const std::exception& error) {
    ADD_FAILURE() << "expected EdenError, got " << folly::exceptionStr(error);
  }

  auto unmount = server.unmount(mountPath(), UnmountOptions{})
                     .via(server.getServerState()->getThreadPool().get());
  ASSERT_TRUE(
      driveMainEventBaseUntil(server, [&] { return unmount.isReady(); }));
}
#endif

TEST(EdenServerMountHealthTest, OnlyRunningMountsAreProbed) {
  EXPECT_TRUE(EdenServer::shouldProbeMountHealth(MountState::RUNNING));

  // Probing any other state asks whether the kernel agrees about a mount it
  // was never told about, or has already forgotten, which reports a
  // DaemonRunningKernelMountMissing that is guaranteed to be false.
  for (auto state :
       {MountState::UNINITIALIZED,
        MountState::INITIALIZING,
        MountState::INITIALIZED,
        MountState::STARTING,
        MountState::FUSE_ERROR,
        MountState::INIT_ERROR,
        MountState::SHUTTING_DOWN,
        MountState::SHUT_DOWN,
        MountState::DESTROYING}) {
    EXPECT_FALSE(EdenServer::shouldProbeMountHealth(state))
        << "MountState " << static_cast<int>(state) << " must not be probed";
  }
}

// Drives the recovery state of one checkout directly.
class CheckoutRecoveryTest : public ::testing::Test {
 protected:
  using Outcome = EdenServer::CheckoutRecoveryOutcome;
  // What an attempt's end asks for: {report the outage, give up}.
  using Ended = std::pair<bool, bool>;
  static constexpr Ended kNothing{false, false};
  static constexpr Ended kReport{true, false};
  static constexpr Ended kReportAndGiveUp{true, true};
  static constexpr Ended kGiveUp{false, true};

  // Runs attempt `number`, which an earlier attempt has `reported` or not.
  Ended attempt(uint32_t number, bool reported, Outcome outcome) {
    auto begun = server().beginCheckoutRecovery(mountPath_);
    EXPECT_TRUE(begun.has_value());
    if (begun) {
      EXPECT_EQ(number, begun->number);
      EXPECT_EQ(reported, begun->reported);
    }
    auto result = server().endCheckoutRecovery(mountPath_, outcome);
    return {result.report, result.gaveUp};
  }

  bool canAttempt() {
    return server().beginCheckoutRecovery(mountPath_).has_value();
  }

 private:
  EdenServer& server() {
    return testServer_.getServer();
  }

  TestServer testServer_;
  const AbsolutePath mountPath_{canonicalPath("/recovering")};
};

TEST_F(CheckoutRecoveryTest, thirdFailureIsReportedAndGivesUp) {
  EXPECT_EQ(kNothing, attempt(1, false, Outcome::Failed));
  EXPECT_EQ(kNothing, attempt(2, false, Outcome::Failed));
  EXPECT_EQ(kReportAndGiveUp, attempt(3, false, Outcome::Failed));
  EXPECT_FALSE(canAttempt());
}

TEST_F(CheckoutRecoveryTest, retryableFailureIsReportedOnceAndRetried) {
  EXPECT_EQ(kNothing, attempt(1, false, Outcome::RetryableFailure));
  EXPECT_EQ(kNothing, attempt(2, false, Outcome::Failed));
  EXPECT_EQ(kReport, attempt(3, false, Outcome::RetryableFailure));
  EXPECT_EQ(kNothing, attempt(4, true, Outcome::RetryableFailure));
  EXPECT_EQ(kNothing, attempt(5, true, Outcome::RetryableFailure));
  EXPECT_TRUE(canAttempt());
}

TEST_F(CheckoutRecoveryTest, otherFailureAfterTheReportGivesUpUnreported) {
  for (uint32_t number = 1; number < 3; ++number) {
    attempt(number, false, Outcome::RetryableFailure);
  }
  EXPECT_EQ(kReport, attempt(3, false, Outcome::RetryableFailure));
  EXPECT_EQ(kGiveUp, attempt(4, true, Outcome::Failed));
  EXPECT_FALSE(canAttempt());
}

TEST_F(CheckoutRecoveryTest, remountAfterTheReportEndsTheOutage) {
  for (uint32_t number = 1; number < 4; ++number) {
    attempt(number, false, Outcome::RetryableFailure);
  }
  EXPECT_EQ(kNothing, attempt(4, true, Outcome::Remounted));
  // The next outage starts over.
  EXPECT_EQ(kNothing, attempt(1, false, Outcome::RetryableFailure));
}

TEST(EdenServerBackingStoreTest, CasStoresAreScopedByManifestAndUseCase) {
  class Factory : public BackingStoreFactory {
   public:
    std::shared_ptr<BackingStore> createBackingStore(
        BackingStoreType,
        const CreateParams&) override {
      ++creations;
      return std::make_shared<FakeBackingStore>();
    }

    size_t creations{0};
  } factory;

  TestServer::Options options;
  options.backingStoreFactory = &factory;
  TestServer testServer{options};
  auto& server = testServer.getServer();

  auto clientDir = testServer.getTmpDir();
  auto configPath = clientDir + RelativePathPiece{"config.toml"};

  auto makeConfig = [&](std::string_view manifest, std::string_view useCase) {
    auto contents = fmt::format(
        "[repository]\ntype = \"cas\"\n"
        "[cas]\nmanifest-digest = \"{}\"\nuse-case = \"{}\"\n"
        "manifest-type = \"caf\"\n",
        manifest,
        useCase);
    writeFile(configPath, folly::StringPiece{contents}).value();
    return CheckoutConfig::loadFromClientDirectory(clientDir, clientDir);
  };

  constexpr std::string_view manifest =
      "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa:1";
  constexpr std::string_view otherManifest =
      "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb:1";

  auto config = makeConfig(manifest, "caf-testing");
  auto store = server.getBackingStore(
      BackingStoreType::CAS, "" /* name: unused for CAS */, *config);

  EXPECT_EQ(
      store,
      server.getBackingStore(
          BackingStoreType::CAS, "" /* name: unused for CAS */, *config));
  EXPECT_EQ(
      store,
      server.getBackingStore(BackingStoreType::CAS, "other-name", *config));

  auto differentManifest = makeConfig(otherManifest, "caf-testing");
  EXPECT_NE(
      store,
      server.getBackingStore(
          BackingStoreType::CAS,
          "" /* name: unused for CAS */,
          *differentManifest));

  auto differentUseCase = makeConfig(manifest, "other-use-case");
  EXPECT_NE(
      store,
      server.getBackingStore(
          BackingStoreType::CAS,
          "" /* name: unused for CAS */,
          *differentUseCase));

  EXPECT_EQ(factory.creations, 3);
}

} // namespace facebook::eden
