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

#include <atomic>
#include <chrono>
#include <coroutine>
#include <csignal>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <exception>
#include <functional>
#include <memory>
#include <optional>
#include <stdexcept>
#include <string>
#include <thread>
#include <utility>
#include <vector>

#include <unistd.h>
#include <fmt/core.h>
#include <glog/logging.h>
#include <folly/ExceptionWrapper.h>
#include <folly/File.h>
#include <folly/Optional.h>
#include <folly/container/HeterogeneousAccess.h>
#include <folly/io/async/fdsock/SocketFds.h>
#include <folly/observer/Observer.h>
#include <folly/synchronization/AtomicUtil.h>
#include <proxygen/httpserver/HTTPServerOptions.h>
#include <thrift/lib/cpp/TApplicationException.h>
#include <thrift/lib/cpp/transport/THeader.h>
#include <thrift/lib/cpp2/FieldRef.h>
#include <thrift/lib/cpp2/Thrift.h>
#include <thrift/lib/cpp2/async/AsyncProcessorFactory.h>
#include <thrift/lib/cpp2/async/ServerPublisherStream.h>
#include <thrift/lib/cpp2/async/ServerStream.h>
#include <thrift/lib/cpp2/async/processor/ServiceHandlerBase.h>
#include <thrift/lib/cpp2/server/Cpp2ConnContext.h>
#include <thrift/lib/cpp2/server/TransportRoutingHandler.h>
#include <thrift/lib/thrift/gen-cpp2/RpcMetadata_types.h>

#include <fmt/format.h>
#include <folly/FileUtil.h>
#include <folly/SocketAddress.h>
#include <folly/String.h>
#include <folly/base64.h>
#include <folly/coro/AsyncGenerator.h>
#include <folly/coro/Task.h>
#include <folly/init/Init.h>
#include <folly/portability/GFlags.h>
#include <thrift/lib/cpp2/async/BiDiStream.h>
#include <thrift/lib/cpp2/async/Sink.h>
#include <thrift/lib/cpp2/protocol/Serializer.h>
#include <thrift/lib/cpp2/server/ThriftServer.h>
#include <thrift/lib/cpp2/transport/http2/common/HTTP2RoutingHandler.h>
#include <thrift/lib/cpp2/transport/rocket/payload/ChecksumPayloadSerializerStrategy.h>
#include <thrift/lib/cpp2/transport/rocket/payload/DefaultPayloadSerializerStrategy.h>
#include <thrift/lib/cpp2/transport/rocket/payload/PayloadSerializer.h>
#include <thrift/lib/cpp2/util/ScopedServerInterfaceThread.h>
#include <wangle/ssl/SSLContextConfig.h>

#include "thrift/lib/rust/client/test/if/gen-cpp2/NativeClientTest.h"
#include "thrift/lib/rust/client/test/if/gen-cpp2/nativeclient_test_types.h"

using facebook::rust::thrift::nativeclient::test::BlobReport;
using facebook::rust::thrift::nativeclient::test::NativeClientTest;
using facebook::rust::thrift::nativeclient::test::TestException;

DEFINE_string(
    tls_cert,
    "",
    "PEM holding the server certificate. Set it, with --tls_key and --tls_ca, "
    "to serve the TCP listener over TLS instead of cleartext.");
DEFINE_string(tls_key, "", "PEM holding the server private key.");
DEFINE_string(
    tls_ca, "", "PEM holding the CA that vouches for client certificates.");
DEFINE_bool(
    checksum,
    false,
    "Swap the process-wide payload serializer for one that validates the "
    "Checksum struct on requests and computes one for replies. The scalar "
    "RequestRpcMetadata.crc32c is validated with or without this.");

DECLARE_uint32(stream_timeout_ms);

namespace {

constexpr uint64_t kFnvOffsetBasis = 14695981039346656037ULL;
constexpr uint64_t kFnvPrime = 1099511628211ULL;

int64_t digestOf(const std::string& bytes) {
  uint64_t hash = kFnvOffsetBasis;
  for (const unsigned char byte : bytes) {
    hash ^= byte;
    hash *= kFnvPrime;
  }
  return static_cast<int64_t>(hash);
}

std::string patternOf(int64_t size) {
  std::string out(static_cast<size_t>(size), '\0');
  for (int64_t i = 0; i < size; ++i) {
    out[static_cast<size_t>(i)] = static_cast<char>((i * 131 + 7) & 0xff);
  }
  return out;
}

std::string socketPath() {
  const char* tmpdir = std::getenv("TMPDIR");
  const std::string directory =
      (tmpdir != nullptr && *tmpdir != '\0') ? tmpdir : "/tmp";
  auto path = fmt::format("{}/nativeclient_e2e_{}.sock", directory, ::getpid());
  // sun_path holds 108 bytes including the terminator, and TMPDIR under a test
  // runner is long enough to overflow it.
  if (path.size() >= 100) {
    path = fmt::format("/tmp/nativeclient_e2e_{}.sock", ::getpid());
  }
  return path;
}

/// The credit the server grants a sink up front
constexpr uint64_t kSinkBufferSize = 4;

struct SharedState {
  std::atomic<int64_t> pings{0};
};

class Handler : public apache::thrift::ServiceHandler<NativeClientTest> {
 public:
  explicit Handler(std::shared_ptr<SharedState> state)
      : state_(std::move(state)) {}

  struct CounterHandler
      : apache::thrift::ServiceHandler<NativeClientTest>::CounterIf {
    int64_t bump(int64_t by) override {
      total_ += by;
      return total_;
    }

    int64_t total() override { return total_; }

   private:
    int64_t total_{0};
  };

  std::unique_ptr<CounterIf> createCounter() override {
    return std::make_unique<CounterHandler>();
  }

  void echo(std::string& out, std::unique_ptr<std::string> message) override {
    out = std::move(*message);
  }

  void ping() override { state_->pings.fetch_add(1); }

  int64_t pingCount() override { return state_->pings.load(); }

  void throwDeclared(
      std::string& out, std::unique_ptr<std::string> reason) override {
    (void)out;
    TestException error;
    error.reason() = std::move(*reason);
    throw error;
  }

  void throwUndeclared(
      std::string& out, std::unique_ptr<std::string> reason) override {
    (void)out;
    throw std::runtime_error(*reason);
  }

  // What SRProxy's `sendServiceRouterError` does, and what
  // `RequestResponseServiceE2ETest.cpp` copies to make a rocket server send an
  // `anyException`.
  void throwAny(
      std::string& out, std::unique_ptr<std::string> reason) override {
    (void)out;
    TestException forwarded;
    forwarded.reason() = *reason;
    auto* const context = getRequestContext();
    if (context != nullptr) {
      // `detail::kHeaderAnyexType` and `detail::kHeaderAnyex`
      context->getHeader()->setHeader(
          "anyext", std::string(apache::thrift::uri<TestException>()));
      context->getHeader()->setHeader(
          "anyex",
          folly::base64Encode(
              apache::thrift::CompactSerializer::serialize<std::string>(
                  forwarded)));
    }
    throw apache::thrift::TApplicationException("forwarded: " + *reason);
  }

  void makeBlob(std::string& out, int64_t size) override {
    out = patternOf(size);
  }

  void inspectBlob(
      BlobReport& out, std::unique_ptr<std::string> blob) override {
    out.size() = static_cast<int64_t>(blob->size());
    out.digest() = digestOf(*blob);
  }

  void echoBlob(
      std::string& out, std::unique_ptr<std::string> payload) override {
    out = std::move(*payload);
  }

  void echoHeader(std::string& out, std::unique_ptr<std::string> key) override {
    auto* const context = getRequestContext();
    if (context == nullptr) {
      return;
    }
    const auto& headers = context->getHeader()->getHeaders();
    const auto found = headers.find(*key);
    if (found != headers.end()) {
      out = found->second;
    }
  }

  // `THeader::getClientType()` cannot answer this: rocket synthesizes a THeader
  // whose client type is left at the default, so it reports HEADER too.
  int32_t clientType() override {
    auto* const context = getRequestContext();
    if (context == nullptr) {
      return -1;
    }
    const auto* const connection = context->getConnectionContext();
    if (connection == nullptr) {
      return -1;
    }
    const auto transport = connection->getTransportType();
    return transport.has_value() ? static_cast<int32_t>(*transport) : -1;
  }

  void respondWithHeader(
      std::unique_ptr<std::string> key,
      std::unique_ptr<std::string> value) override {
    auto* const context = getRequestContext();
    if (context != nullptr) {
      context->getHeader()->setHeader(*key, *value);
    }
  }

  apache::thrift::ResponseAndServerStream<int64_t, int64_t> countTo(
      int64_t limit) override {
    auto [stream, publisher] =
        apache::thrift::ServerStream<int64_t>::createPublisher();
    for (int64_t value = 0; value < limit; ++value) {
      publisher.next(value);
    }
    std::move(publisher).complete();
    return {limit, std::move(stream)};
  }

  apache::thrift::ResponseAndSinkConsumer<int64_t, std::string, int64_t>
  collect(int64_t expected) override {
    return {
        expected,
        apache::thrift::SinkConsumer<std::string, int64_t>{
            [](folly::coro::AsyncGenerator<std::string&&> items)
                -> folly::coro::Task<int64_t> {
              int64_t total = 0;
              while (auto item = co_await items.next()) {
                total += static_cast<int64_t>(item->size());
              }
              co_return total;
            },
            kSinkBufferSize}};
  }

  apache::thrift::ResponseAndSinkConsumer<int64_t, std::string, int64_t>
  collectOrThrow(int64_t expected) override {
    return {
        expected,
        apache::thrift::SinkConsumer<std::string, int64_t>{
            [](folly::coro::AsyncGenerator<std::string&&> items)
                -> folly::coro::Task<int64_t> {
              int64_t count = 0;
              // The declared exception arrives as a throw out of the
              // generator, and the count is how many items preceded it.
              try {
                while (co_await items.next()) {
                  ++count;
                }
              } catch (const TestException&) {
              }
              co_return count;
            },
            kSinkBufferSize}};
  }

  apache::thrift::ResponseAndSinkConsumer<int64_t, std::string, int64_t>
  collectThenThrow(std::unique_ptr<std::string> reason) override {
    return {
        0,
        apache::thrift::SinkConsumer<std::string, int64_t>{
            [reason = std::move(reason)](
                folly::coro::AsyncGenerator<std::string&&> items)
                -> folly::coro::Task<int64_t> {
              while (co_await items.next()) {
              }
              TestException error;
              error.reason() = *reason;
              throw error;
            },
            kSinkBufferSize}};
  }

  apache::thrift::ResponseAndStreamTransformation<int64_t, std::string, int64_t>
  exchange(int64_t expected) override {
    return {
        expected,
        {[](folly::coro::AsyncGenerator<std::string&&> items)
             -> folly::coro::AsyncGenerator<int64_t&&> {
           while (auto item = co_await items.next()) {
             co_yield static_cast<int64_t>(item->size());
           }
         },
         static_cast<int32_t>(kSinkBufferSize)}};
  }

  void readPassedFds(std::string& out) override {
    auto* const context = getRequestContext();
    if (context == nullptr) {
      return;
    }
    auto fds = context->getHeader()->fds.releaseReceived();
    std::vector<std::string> contents;
    for (auto& file : fds) {
      std::string data;
      if (folly::readFile(file.fd(), data)) {
        contents.push_back(std::move(data));
      }
    }
    out = folly::join("\n", contents);
  }

  void sleepMs(int64_t millis) override {
    std::this_thread::sleep_for(std::chrono::milliseconds(millis));
  }

 private:
  std::shared_ptr<SharedState> state_;
};

/// Unlike rocket and THeader, HTTP/2 has no routing handler of its own unless
/// one is installed: `ThriftServer::setup` adds only those two
/// (`ThriftServer.cpp:643-648`). `h2` is already in `defaultNextProtocols()`,
/// so the TLS listener advertises a protocol nothing would have answered.
std::unique_ptr<apache::thrift::HTTP2RoutingHandler> http2RoutingHandler(
    apache::thrift::ThriftServer& server) {
  auto options = std::make_unique<proxygen::HTTPServerOptions>();
  options->threads = static_cast<size_t>(server.getNumIOWorkerThreads());
  options->idleTimeout = server.getIdleTimeout();
  options->shutdownOn = {SIGINT, SIGTERM};
  return std::make_unique<apache::thrift::HTTP2RoutingHandler>(
      std::move(options), server.getThriftProcessor(), server);
}

void configure(apache::thrift::ThriftServer& server) {
  server.setNumIOWorkerThreads(2);
  // A THeader connection is refused by default: LegacyTransport::DEFAULT plus
  // THRIFT_FLAG(server_header_reject_all), which is compiled true
  // (Cpp2Connection.cpp:40,704-712). A unit-test build happens to force that
  // flag false, so saying ALLOWED here changes nothing today -- but it says
  // what the test depends on instead of leaning on the test-only override.
  server.setLegacyTransport(
      apache::thrift::ThriftServer::LegacyTransport::ALLOWED);
  server.setGetLoad([](const std::string& metric) {
    return static_cast<int64_t>(metric.size());
  });
  // Sync handlers block their worker, and the suite fires 200 concurrent calls
  // plus a sleeping one it expects to time out without stalling the rest.
  server.setNumCPUWorkerThreads(16);
  server.addRoutingHandler(http2RoutingHandler(server));
}

void configureWithTls(apache::thrift::ThriftServer& server) {
  configure(server);

  auto ssl = std::make_shared<wangle::SSLContextConfig>();
  ssl->setCertificate(FLAGS_tls_cert, FLAGS_tls_key, "");
  ssl->clientCAFiles = std::vector<std::string>{FLAGS_tls_ca};
  ssl->sessionContext = "nativeclient_e2e";
  // Rocket is selected by ALPN and nothing else, and setSSLConfig turns
  // alpnAllowMismatch off, so a listener that advertises no protocol takes no
  // connection at all.
  ssl->setNextProtocols(**apache::thrift::ThriftServer::defaultNextProtocols());

  server.setSSLConfig(std::move(ssl));
  server.setSSLPolicy(apache::thrift::SSLPolicy::REQUIRED);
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

  FLAGS_logtostderr = 1;
  FLAGS_stream_timeout_ms = 30'000;
  const folly::Init init(&argc, &argv);

  if (FLAGS_checksum) {
    apache::thrift::rocket::PayloadSerializer::initialize(
        apache::thrift::rocket::ChecksumPayloadSerializerStrategy<
            apache::thrift::rocket::DefaultPayloadSerializerStrategy>());
  }

  auto state = std::make_shared<SharedState>();
  const auto path = socketPath();
  ::unlink(path.c_str());

  apache::thrift::ScopedServerInterfaceThread tcp(
      std::make_shared<Handler>(state),
      "::1",
      0,
      FLAGS_tls_cert.empty() ? configure : configureWithTls);
  apache::thrift::ScopedServerInterfaceThread uds(
      std::make_shared<Handler>(state),
      folly::SocketAddress::makeFromPath(path),
      FLAGS_tls_cert.empty() ? configure : configureWithTls);

  fmt::print("{{\"port\":{},\"uds\":\"{}\"}}\n", tcp.getPort(), path);
  std::fflush(stdout);

  int signalNumber = 0;
  ::sigwait(&stopSignals, &signalNumber);
  ::unlink(path.c_str());
  return 0;
}
