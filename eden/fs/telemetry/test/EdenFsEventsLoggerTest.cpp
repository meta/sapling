/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#include "eden/fs/telemetry/EdenFsEventsLogger.h"

#include <gtest/gtest.h>
#include <memory>
#include <string>
#include <utility>

#include "eden/common/telemetry/DynamicEvent.h"
#include "eden/common/telemetry/LogEvent.h"
#include "eden/fs/telemetry/IXplatLogger.h"
#include "eden/fs/telemetry/LogEvent.h"
#include "eden/fs/telemetry/XplatKeys.h"

using namespace facebook::eden;

namespace {

class SpyXplatLogger : public IXplatLogger {
 public:
  int callCount{0};
  std::string lastCategory;
  DynamicEvent lastEvent;

  void logEvent(std::string_view category, const DynamicEvent& event) override {
    lastCategory = std::string{category};
    lastEvent = event;
    ++callCount;
  }
};

struct TestTypedEvent : public TestEvent {
  std::string str;
  int number = 0;

  TestTypedEvent(std::string str, int number)
      : str(std::move(str)), number(number) {}

  void populate(DynamicEvent& event) const override {
    event.addString("str", str);
    event.addInt("number", number);
  }

  const char* getType() const override {
    return "test_typed_event";
  }
};

struct TestTypelessEvent : public TypelessTestEvent {
  std::string str;
  int number = 0;

  TestTypelessEvent(std::string str, int number)
      : str(std::move(str)), number(number) {}

  void populate(DynamicEvent& event) const override {
    event.addString("str", str);
    event.addInt("number", number);
  }
};

TEST(EdenFsEventsLoggerTest, typedEventUsesRetainedXplatLogger) {
  auto spyXplatLogger = std::make_shared<SpyXplatLogger>();
  std::weak_ptr<SpyXplatLogger> weakXplatLogger = spyXplatLogger;
  EdenFsEventsLogger logger{spyXplatLogger};
  spyXplatLogger.reset();

  logger.logEvent(TestTypedEvent{"hello", 42});

  auto retainedXplatLogger = weakXplatLogger.lock();
  ASSERT_NE(nullptr, retainedXplatLogger);
  EXPECT_EQ(1, retainedXplatLogger->callCount);
  EXPECT_EQ(
      std::string{xplat_keys::kEventsCategory},
      retainedXplatLogger->lastCategory);

  const auto& strings = retainedXplatLogger->lastEvent.getStringMap();
  EXPECT_EQ("hello", strings.at("str"));
  EXPECT_EQ("test_typed_event", strings.at(std::string{xplat_keys::kType}));

  const auto& ints = retainedXplatLogger->lastEvent.getIntMap();
  EXPECT_EQ(42, ints.at("number"));
}

TEST(EdenFsEventsLoggerTest, typelessEventOmitsType) {
  auto spyXplatLogger = std::make_shared<SpyXplatLogger>();
  EdenFsEventsLogger logger{spyXplatLogger};

  logger.logEvent(TestTypelessEvent{"world", 99});

  EXPECT_EQ(1, spyXplatLogger->callCount);
  EXPECT_EQ(
      std::string{xplat_keys::kEventsCategory}, spyXplatLogger->lastCategory);

  const auto& strings = spyXplatLogger->lastEvent.getStringMap();
  EXPECT_EQ("world", strings.at("str"));
  EXPECT_EQ(strings.end(), strings.find(std::string{xplat_keys::kType}));

  const auto& ints = spyXplatLogger->lastEvent.getIntMap();
  EXPECT_EQ(99, ints.at("number"));
}

FinishedCheckout makeFinishedCheckout() {
  return FinishedCheckout{"NORMAL", 1.0, true, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0};
}

TEST(EdenFsEventsLoggerTest, checkoutLogsBlockIoDeltas) {
  proc_util::BlockIoStats atStart;
  atStart.process = proc_util::ProcessIoStats{1000, 100};
  atStart.cgroup = proc_util::CgroupIoStats{10, 1, 2000, 200, 5000, 4000, {}};
  proc_util::BlockIoStats atEnd;
  atEnd.process = proc_util::ProcessIoStats{1300, 150};
  atEnd.cgroup = proc_util::CgroupIoStats{17, 3, 2600, 260, 5700, 4100, {}};

  auto event = makeFinishedCheckout();
  event.populateBlockIo(atStart, atEnd);
  DynamicEvent dynamic;
  event.populate(dynamic);
  const auto& ints = dynamic.getIntMap();
  EXPECT_EQ(300, ints.at(std::string{xplat_keys::kBlockReadBytes}));
  EXPECT_EQ(50, ints.at(std::string{xplat_keys::kBlockWriteBytes}));
  EXPECT_EQ(7, ints.at(std::string{xplat_keys::kBlockReadRequests}));
  EXPECT_EQ(2, ints.at(std::string{xplat_keys::kBlockWriteRequests}));
  EXPECT_EQ(700, ints.at(std::string{xplat_keys::kIoStallSomeUs}));
  EXPECT_EQ(100, ints.at(std::string{xplat_keys::kIoStallFullUs}));
}

TEST(EdenFsEventsLoggerTest, checkoutOmitsBlockIoRequestsWhenADeviceWentAway) {
  // 7:0 went away with its 50 read requests while 259:0 took 80 more.
  proc_util::BlockIoStats atStart;
  atStart.cgroup =
      proc_util::CgroupIoStats{1050, 10, 0, 0, 5000, 4000, {"259:0", "7:0"}};
  proc_util::BlockIoStats atEnd;
  atEnd.cgroup =
      proc_util::CgroupIoStats{1080, 12, 0, 0, 5700, 4100, {"259:0"}};

  auto event = makeFinishedCheckout();
  event.populateBlockIo(atStart, atEnd);
  DynamicEvent dynamic;
  event.populate(dynamic);
  const auto& ints = dynamic.getIntMap();
  EXPECT_EQ(ints.end(), ints.find(std::string{xplat_keys::kBlockReadRequests}));
  EXPECT_EQ(
      ints.end(), ints.find(std::string{xplat_keys::kBlockWriteRequests}));
  EXPECT_EQ(700, ints.at(std::string{xplat_keys::kIoStallSomeUs}));

  // A device the cgroup first used during the checkout counted from zero.
  atStart.cgroup->devices = {"259:0"};
  atEnd.cgroup->devices = {"259:0", "7:0"};
  auto grown = makeFinishedCheckout();
  grown.populateBlockIo(atStart, atEnd);
  DynamicEvent grownDynamic;
  grown.populate(grownDynamic);
  EXPECT_EQ(
      30,
      grownDynamic.getIntMap().at(std::string{xplat_keys::kBlockReadRequests}));
}

TEST(EdenFsEventsLoggerTest, checkoutOmitsBlockIoCounterThatWentBackwards) {
  proc_util::BlockIoStats atStart;
  atStart.process = proc_util::ProcessIoStats{1000, 100};
  atStart.cgroup = proc_util::CgroupIoStats{10, 1, 2000, 200, 5000, 4000, {}};
  proc_util::BlockIoStats atEnd;
  atEnd.process = proc_util::ProcessIoStats{1300, 150};
  atEnd.cgroup = proc_util::CgroupIoStats{4, 3, 2600, 260, 5700, 4100, {}};

  auto event = makeFinishedCheckout();
  event.populateBlockIo(atStart, atEnd);
  DynamicEvent dynamic;
  event.populate(dynamic);
  const auto& ints = dynamic.getIntMap();
  EXPECT_EQ(ints.end(), ints.find(std::string{xplat_keys::kBlockReadRequests}));
  EXPECT_EQ(2, ints.at(std::string{xplat_keys::kBlockWriteRequests}));
  EXPECT_EQ(300, ints.at(std::string{xplat_keys::kBlockReadBytes}));
  EXPECT_EQ(700, ints.at(std::string{xplat_keys::kIoStallSomeUs}));
}

TEST(EdenFsEventsLoggerTest, checkoutOmitsBlockIoWithoutAccounting) {
  // Without a cgroup of its own the daemon still has its process counters.
  proc_util::BlockIoStats atStart;
  atStart.process = proc_util::ProcessIoStats{1000, 100};
  proc_util::BlockIoStats atEnd;
  atEnd.process = proc_util::ProcessIoStats{1300, 150};

  auto event = makeFinishedCheckout();
  event.populateBlockIo(atStart, atEnd);
  DynamicEvent dynamic;
  event.populate(dynamic);
  const auto& ints = dynamic.getIntMap();
  EXPECT_EQ(300, ints.at(std::string{xplat_keys::kBlockReadBytes}));
  EXPECT_EQ(ints.end(), ints.find(std::string{xplat_keys::kBlockReadRequests}));
  EXPECT_EQ(ints.end(), ints.find(std::string{xplat_keys::kIoStallSomeUs}));

  // Without pressure accounting the cgroup still has its request counts.
  atStart.cgroup = proc_util::CgroupIoStats{10, 1, 0, 0, {}, {}, {}};
  atEnd.cgroup = proc_util::CgroupIoStats{17, 3, 0, 0, {}, {}, {}};
  auto noPressure = makeFinishedCheckout();
  noPressure.populateBlockIo(atStart, atEnd);
  DynamicEvent noPressureDynamic;
  noPressure.populate(noPressureDynamic);
  const auto& noPressureInts = noPressureDynamic.getIntMap();
  EXPECT_EQ(7, noPressureInts.at(std::string{xplat_keys::kBlockReadRequests}));
  EXPECT_EQ(
      noPressureInts.end(),
      noPressureInts.find(std::string{xplat_keys::kIoStallSomeUs}));

  // Nothing at all on a platform without either.
  auto bare = makeFinishedCheckout();
  bare.populateBlockIo(proc_util::BlockIoStats{}, proc_util::BlockIoStats{});
  DynamicEvent bareDynamic;
  bare.populate(bareDynamic);
  EXPECT_EQ(
      bareDynamic.getIntMap().end(),
      bareDynamic.getIntMap().find(std::string{xplat_keys::kBlockReadBytes}));
}

} // namespace
