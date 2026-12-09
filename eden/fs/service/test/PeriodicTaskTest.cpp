/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#include "eden/fs/service/PeriodicTask.h"

#include <chrono>
#include <functional>
#include <memory>
#include <stdexcept>
#include <thread>
#include <utility>

#include <folly/Range.h>
#include <folly/io/async/EventBase.h>
#include <folly/io/async/EventBaseManager.h>
#include <folly/logging/testing/TestLogHandler.h>
#include <folly/logging/xlog.h>
#include <gmock/gmock.h>
#include <gtest/gtest.h>
#include <thrift/lib/cpp2/server/ThriftServer.h>

#include "eden/fs/service/EdenServer.h"
#include "eden/fs/testharness/TestServer.h"

using folly::EventBase;
using folly::StringPiece;
using std::make_shared;
using testing::ElementsAre;
using testing::MatchesRegex;
using namespace facebook::eden;
using namespace std::chrono_literals;

namespace {

class TestTask : public PeriodicTask {
 public:
  explicit TestTask(
      EdenServer* server,
      StringPiece name,
      std::function<void()>&& fn)
      : PeriodicTask(server->getMainEventBase(), name.str()),
        fn_(std::move(fn)) {}

  void runTask() override {
    fn_();
  }

 private:
  std::function<void()> fn_;
};

/**
 * PreciseEventBase causes the current thread to use an EventBase with a 1ms
 * tick interval while the PreciseEventBase object exists.
 *
 * By default EventBase uses a 10ms tick interval for it's HHWheelTimer.
 * This causes tasks to run up to 10ms behind the scheduled time (and for some
 * reason 20ms behind every once in a while).
 *
 * Set up the EventBase for our thread with a smaller 1ms tick duration so we
 * can check the intervals a little more precisely.  Otherwise we would need
 * to sleep for longer (and make the test longer) to have high confidence that
 * the test intervals are being run correctly.
 */
struct PreciseEventBase {
 public:
  PreciseEventBase() {
    folly::EventBaseManager::get()->setEventBase(
        &eventBase, /*takeOwnership=*/false);
  }
  ~PreciseEventBase() {
    folly::EventBaseManager::get()->clearEventBase();
  }

  folly::EventBase eventBase{1ms};
};

class PeriodicTaskTest : public ::testing::Test {
 protected:
  EdenServer& getServer() {
    return testServer_.getServer();
  }

  void runServer() {
    // Add log statements around serve primarily so we can tell in the test
    // output how long the server ran for.  We previously had some test failures
    // because EdenServer took a long time to start, so our 200ms timeout
    // expired before the server had actually run for any significant length of
    // time.
    XLOG(INFO, "serve start");
    auto& thriftServer = getServer().getServer();
    thriftServer->serve();
    XLOG(INFO, "serve done");
  }

  PreciseEventBase preciseEventBase_;
  TestServer testServer_;
};

} // namespace

TEST(PeriodicTaskSchedulingTest, initialDelayOnlyAppliesWhenStarting) {
  struct TimerOnlyTask : PeriodicTask {
    using PeriodicTask::PeriodicTask;
    void runTask() override {}
  };
  EventBase eventBase{1ms};
  TimerOnlyTask task(&eventBase, "first_tick");
  constexpr auto period = 1h;
  const auto started = std::chrono::steady_clock::now();
  task.updateInterval(period);
  const auto remaining = task.getTimeRemaining();
  EXPECT_LE(remaining, 2 * period);
  EXPECT_GE(
      remaining + (std::chrono::steady_clock::now() - started) + 1ms, period);

  task.updateInterval(0ms);
  EXPECT_EQ(0ms, task.getTimeRemaining());
  task.updateInterval(
      period, 50ms, PeriodicTask::InitialDelay::SplayWithinInterval);
  const auto early = task.getTimeRemaining();
  EXPECT_LE(early, period);
  // An unchanged interval must not re-arm the timer using the default policy.
  task.updateInterval(period);
  EXPECT_LE(task.getTimeRemaining(), early);
  task.updateInterval(0ms);
}

TEST_F(PeriodicTaskTest, taskException) {
  // Make sure that the periodic task keeps getting run even after it throws an
  // exception and that the exception isn't propagated up farther to the main
  // thread.
  constexpr auto kInterval = 10ms;
  constexpr size_t kNumInvocations = 5;
  size_t count = 0;
  TestTask task(&getServer(), "test_task", [&] {
    ++count;
    if (count == kNumInvocations) {
      getServer().stop();
    }
    throw std::runtime_error("exception just for testing");
  });
  task.updateInterval(kInterval);

  runServer();
  ASSERT_EQ(kNumInvocations, count);
}

TEST_F(PeriodicTaskTest, slowTask) {
  // Add a log handler to record messages logged by the PeriodicTask code.
  auto logHandler = make_shared<folly::TestLogHandler>();
  folly::LoggerDB::get()
      .getCategory("eden/fs/service/PeriodicTask")
      ->addHandler(logHandler);

  // TODO(T93776519) remove once Buck v2 strips the fbcode prefix.
  folly::LoggerDB::get()
      .getCategory("fbcode/eden/fs/service/PeriodicTask")
      ->addHandler(logHandler);

  // Schedule a slow periodic task.
  // We test to make sure that log messages are generated about the fact that it
  // runs slowly.
  constexpr auto kInterval = 10ms;
  constexpr auto kSlowTime = 70ms;
  constexpr size_t kNumInvocations = 8;
  size_t count = 0;
  TestTask task(&getServer(), "test_task", [&] {
    ++count;
    if (count == kNumInvocations) {
      getServer().stop();
    }
    /* sleep override */ std::this_thread::sleep_for(kSlowTime);
  });
  task.updateInterval(kInterval);

  // Run the server.
  runServer();
  ASSERT_EQ(kNumInvocations, count);

  // The PeriodicTask code should have logged on the 1st, 2nd, and 4th, and 8th
  // invocations of the slow task (it logs every 2^N iterations)
  auto logMessages = logHandler->getMessageValues();
  EXPECT_THAT(
      logHandler->getMessageValues(),
      ElementsAre(
          MatchesRegex(
              "slow periodic task: test_task took .*ms; "
              "has run slowly 1 times"),
          MatchesRegex(
              "slow periodic task: test_task took .*ms; "
              "has run slowly 2 times"),
          MatchesRegex(
              "slow periodic task: test_task took .*ms; "
              "has run slowly 4 times"),
          MatchesRegex(
              "slow periodic task: test_task took .*ms; "
              "has run slowly 8 times")));
}

namespace {
class CountingTask : public PeriodicTask {
 public:
  explicit CountingTask(EventBase* evb) : PeriodicTask{evb, "counting_task"} {}
  void runTask() override {
    ++runs;
  }
  size_t runs{0};
};
} // namespace

// Destroying the EventBase while a task is scheduled must neither run the
// task nor re-arm it on the timer being destroyed: the task keeps wheel_
// pointing at the freed timer, and a later destruction then touches it
// (heap-use-after-free in cancelTimeoutImpl).
TEST(PeriodicTaskTeardownTest, eventBaseDestroyedWhileTaskScheduled) {
  auto evb = std::make_unique<EventBase>();
  CountingTask task{evb.get()};
  task.updateInterval(1h, kSlowTaskLimit, PeriodicTask::InitialDelay::Fixed);
  evb.reset();
  EXPECT_EQ(0, task.runs);
}
