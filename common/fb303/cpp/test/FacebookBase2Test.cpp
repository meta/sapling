// Copyright (c) Meta Platforms, Inc. and affiliates.

#include "common/fb303/cpp/FacebookBase2.h"

#include <unistd.h>

#include <folly/Synchronized.h>
#include <folly/system/ThreadName.h>
#include <gmock/gmock.h>
#include <gtest/gtest.h>
#include <thrift/lib/cpp2/util/ScopedServerInterfaceThread.h>

using facebook::fb303::fbData;
using ::testing::Contains;
using ::testing::Pair;
using ::testing::StartsWith;

namespace {

class TestHandler : public facebook::fb303::FacebookBase2 {
 public:
  TestHandler() : FacebookBase2("fb303_test") {}

  void getSelectedCounters(
      std::map<std::string, int64_t>& _return,
      std::unique_ptr<std::vector<std::string>> keys) override {
    *selectedCountersThread_.wlock() =
        folly::getCurrentThreadName().value_or("");
    FacebookBase2::getSelectedCounters(_return, std::move(keys));
  }

  void getCounters(std::map<std::string, int64_t>& _return) override {
    *countersThread_.wlock() = folly::getCurrentThreadName().value_or("");
    FacebookBase2::getCounters(_return);
  }

  void getRegexCounters(
      std::map<std::string, int64_t>& _return,
      std::unique_ptr<std::string> regex) override {
    *regexCountersThread_.wlock() = folly::getCurrentThreadName().value_or("");
    FacebookBase2::getRegexCounters(_return, std::move(regex));
  }

  std::string selectedCountersThread() const {
    return *selectedCountersThread_.rlock();
  }

  std::string countersThread() const {
    return *countersThread_.rlock();
  }

  std::string regexCountersThread() const {
    return *regexCountersThread_.rlock();
  }

 private:
  folly::Synchronized<std::string> selectedCountersThread_;
  folly::Synchronized<std::string> countersThread_;
  folly::Synchronized<std::string> regexCountersThread_;
};

class FacebookBase2Test : public ::testing::Test {
 protected:
  void SetUp() override {
    handler_ = std::make_shared<TestHandler>();
    server_ =
        std::make_unique<apache::thrift::ScopedServerInterfaceThread>(handler_);
    client_ = server_->newClient<
        apache::thrift::Client<facebook::fb303::cpp2::FacebookService>>();
  }

  std::shared_ptr<TestHandler> handler_;
  std::unique_ptr<apache::thrift::ScopedServerInterfaceThread> server_;
  std::unique_ptr<
      apache::thrift::Client<facebook::fb303::cpp2::FacebookService>>
      client_;
};

} // namespace

TEST_F(FacebookBase2Test, selectedCountersRunOnCountersExecutor) {
  fbData->setCounter("fb303_test.x", 42);

  std::map<std::string, int64_t> counters;
  client_->sync_getSelectedCounters(
      counters, {"fb303_test.x", "fb303_test.missing"});

  EXPECT_EQ(counters, (std::map<std::string, int64_t>{{"fb303_test.x", 42}}));
  EXPECT_THAT(handler_->selectedCountersThread(), StartsWith("GetCountersCPU"));
}

TEST_F(FacebookBase2Test, allCountersRunOnCountersExecutor) {
  fbData->setCounter("fb303_test.r", 7);

  std::map<std::string, int64_t> counters;
  client_->sync_getCounters(counters);

  EXPECT_THAT(counters, Contains(Pair("fb303_test.r", 7)));
  EXPECT_THAT(handler_->countersThread(), StartsWith("GetCountersCPU"));
}

TEST_F(FacebookBase2Test, regexCountersRunOnCountersExecutor) {
  fbData->setCounter("fb303_test.re1", 1);
  fbData->setCounter("fb303_test.re2", 2);
  fbData->setCounter("fb303_test.other", 3);

  std::map<std::string, int64_t> counters;
  client_->sync_getRegexCounters(counters, "fb303_test\\.re[0-9]");

  const std::map<std::string, int64_t> expected{
      {"fb303_test.re1", 1}, {"fb303_test.re2", 2}};
  EXPECT_EQ(counters, expected);
  EXPECT_THAT(handler_->regexCountersThread(), StartsWith("GetCountersCPU"));
}

TEST_F(FacebookBase2Test, getCounter) {
  fbData->setCounter("fb303_test.c", 5);

  EXPECT_EQ(client_->sync_getCounter("fb303_test.c"), 5);
}

TEST_F(FacebookBase2Test, options) {
  client_->sync_setOption("fb303_test.opt", "v");

  std::string value;
  client_->sync_getOption(value, "fb303_test.opt");
  EXPECT_EQ(value, "v");

  std::map<std::string, std::string> options;
  client_->sync_getOptions(options);
  EXPECT_THAT(options, Contains(Pair("fb303_test.opt", "v")));

  std::string unset;
  client_->sync_getOption(unset, "fb303_test.never_set");
  EXPECT_EQ(unset, "");
}

TEST_F(FacebookBase2Test, getPid) {
  EXPECT_EQ(client_->sync_getPid(), getpid());
}

TEST_F(FacebookBase2Test, exportedValue) {
  fbData->setExportedValue("fb303_test.ev", "abc");

  std::string value;
  client_->sync_getExportedValue(value, "fb303_test.ev");
  EXPECT_EQ(value, "abc");
}
