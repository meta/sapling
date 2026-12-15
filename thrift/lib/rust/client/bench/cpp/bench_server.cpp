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

#include <csignal>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <memory>
#include <string>
#include <utility>

#include <unistd.h>
#include <fmt/core.h>
#include <gflags/gflags.h>
#include <folly/io/IOBuf.h>
#include <thrift/lib/cpp2/async/AsyncProcessorFactory.h>
#include <thrift/lib/cpp2/async/processor/HandlerCallback.h>
#include <thrift/lib/cpp2/async/processor/ServiceHandlerBase.h>

#include <fmt/format.h>

#include <folly/SocketAddress.h>
#include <folly/init/Init.h>
#include <thrift/lib/cpp2/server/ThriftServer.h>
#include <thrift/lib/cpp2/util/ScopedServerInterfaceThread.h>

#include "thrift/lib/rust/client/bench/if/gen-cpp2/BenchService.h"
#include "thrift/lib/rust/client/bench/if/gen-cpp2/bench_types.h"

DEFINE_int32(io_threads, 0, "IO worker threads, 0 for one per core");

namespace {

using common::rust::thrift::nativeclient::bench::BenchService;
using common::rust::thrift::nativeclient::bench::Payload;

class BenchHandler : public apache::thrift::ServiceHandler<BenchService> {
 public:
  void async_eb_echo(
      apache::thrift::HandlerCallbackPtr<std::unique_ptr<Payload>> callback,
      std::unique_ptr<Payload> payload) override {
    callback->result(std::move(payload));
  }

  void async_eb_sink(
      apache::thrift::HandlerCallbackPtr<::std::int64_t> callback,
      std::unique_ptr<Payload> payload) override {
    callback->result(
        static_cast<::std::int64_t>(payload->computeChainDataLength()));
  }

  void async_eb_source(
      apache::thrift::HandlerCallbackPtr<std::unique_ptr<Payload>> callback,
      ::std::int64_t size) override {
    auto response = folly::IOBuf::create(static_cast<std::size_t>(size));
    response->append(static_cast<std::size_t>(size));
    callback->result(std::move(response));
  }
};

std::string socketPath() {
  const char* tmpdir = std::getenv("TMPDIR");
  const std::string directory =
      (tmpdir != nullptr && *tmpdir != '\0') ? tmpdir : "/tmp";
  auto path =
      fmt::format("{}/nativeclient_bench_{}.sock", directory, ::getpid());
  // sun_path holds 108 bytes including the terminator, and TMPDIR under a
  // test runner is long enough to overflow it.
  if (path.size() >= 100) {
    path = fmt::format("/tmp/nativeclient_bench_{}.sock", ::getpid());
  }
  return path;
}

/// Built here rather than through a `ScopedServerInterfaceThread` config
/// callback: that constructor cuts the server to one IO thread and one CPU
/// thread, which makes the server, not the client under test, the thing the
/// concurrent scenarios measure.
std::shared_ptr<apache::thrift::ThriftServer> makeServer(
    const folly::SocketAddress& address) {
  auto server = std::make_shared<apache::thrift::ThriftServer>();
  server->setInterface(std::make_shared<BenchHandler>());
  server->setAddress(address);
  // Neither Rust client under test speaks TLS on this path.
  server->setSSLPolicy(apache::thrift::SSLPolicy::DISABLED);
  // A THeader connection is refused by default: LegacyTransport::DEFAULT plus
  // THRIFT_FLAG(server_header_reject_all), which is compiled true
  // (Cpp2Connection.cpp:40,704-712). The header transport benchmarks dial one
  // deliberately, so say what they depend on.
  server->setLegacyTransport(
      apache::thrift::ThriftServer::LegacyTransport::ALLOWED);
  if (FLAGS_io_threads > 0) {
    server->setNumIOWorkerThreads(FLAGS_io_threads);
  }
  return server;
}

} // namespace

int main(int argc, char** argv) {
  sigset_t stopSignals;
  sigemptyset(&stopSignals);
  sigaddset(&stopSignals, SIGTERM);
  sigaddset(&stopSignals, SIGINT);
  // Blocked before any server thread exists, so every thread inherits the mask
  // and sigwait() below is the only thing that can take the signal.
  ::pthread_sigmask(SIG_BLOCK, &stopSignals, nullptr);

  const folly::Init init(&argc, &argv);

  const auto path = socketPath();
  ::unlink(path.c_str());

  apache::thrift::ScopedServerInterfaceThread tcp(
      makeServer(folly::SocketAddress("::1", 0)));
  apache::thrift::ScopedServerInterfaceThread uds(
      makeServer(folly::SocketAddress::makeFromPath(path)));

  // The benchmark reads this line to learn where to dial, so both listeners
  // are up by the time it is printed.
  fmt::print("{{\"port\":{},\"uds\":\"{}\"}}\n", tcp.getPort(), path);
  std::fflush(stdout);

  int signal = 0;
  ::sigwait(&stopSignals, &signal);
  ::unlink(path.c_str());
  return 0;
}
