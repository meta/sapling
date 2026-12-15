/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

#include <cstdio>

#include <fmt/core.h>
#include <folly/SocketAddress.h>
#include <folly/init/Init.h>
#include <folly/io/IOBuf.h>
#include <folly/io/async/AsyncSocket.h>
#include <folly/io/async/EventBase.h>
#include <thrift/lib/cpp2/async/RocketClientChannel.h>

#include "thrift/lib/rust/client/bench/if/gen-cpp2/BenchServiceAsyncClient.h"

int main(int argc, char** argv) {
  const folly::Init init(&argc, &argv);
  if (argc != 2) {
    fmt::print(stderr, "usage: {} ADDRESS\n", argv[0]);
    return 2;
  }
  folly::SocketAddress address;
  address.setFromIpPort(argv[1]);

  folly::EventBase eventBase;
  apache::thrift::Client<
      common::rust::thrift::nativeclient::bench::BenchService>
      client(
          apache::thrift::RocketClientChannel::newChannel(
              folly::AsyncSocket::newSocket(&eventBase, address)));
  folly::IOBuf reply;
  client.sync_echo(reply, *folly::IOBuf::copyBuffer("ping"));
  fmt::print("replied\n");
  std::fflush(stdout);
  return 0;
}
