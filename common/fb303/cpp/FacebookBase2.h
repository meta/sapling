/*
 *  Copyright (c) 2004-present, Facebook, Inc.
 *  All rights reserved.
 *
 *  This source code is licensed under the BSD-style license found in the
 *  LICENSE file in the root directory of this source tree. An additional grant
 *  of patent rights can be found in the PATENTS file in the same directory.
 *
 */
#pragma once

#include <unistd.h>

#include <string>

#include <common/fb303/if/gen-cpp2/FacebookService.h>
#include <fb303/BaseService.h>
#include <fb303/ServiceData.h>

namespace folly {
class EventBaseManager;
}

namespace facebook {
namespace fb303 {

// Counters, options, exported values and aliveSince are served by
// fb303::BaseService, as in the internal FacebookBase2.
class FacebookBase2
    : public BaseService,
      virtual public apache::thrift::ServiceHandler<cpp2::FacebookService> {
 public:
  explicit FacebookBase2(std::string name) : BaseService{std::move(name)} {}

  void setEventBaseManager(folly::EventBaseManager*) {}

  int64_t getPid() override {
    return getpid();
  }
};

/// Stub
class FacebookBase2DeprecationMigration : public FacebookBase2 {
 protected:
  explicit FacebookBase2DeprecationMigration(std::string name)
      : FacebookBase2(std::move(name)) {}
};

} // namespace fb303
} // namespace facebook
