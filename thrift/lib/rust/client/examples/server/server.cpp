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

#include <algorithm>
#include <cctype>
#include <chrono>
#include <csignal>
#include <cstdint>
#include <cstdio>
#include <exception>
#include <memory>
#include <sstream>
#include <stdexcept>
#include <string>
#include <utility>

#include <unistd.h>
#include <folly/SocketAddress.h>
#include <folly/coro/AsyncGenerator.h>
#include <folly/coro/Invoke.h>
#include <folly/coro/Sleep.h>
#include <folly/coro/Task.h>
#include <folly/init/Init.h>
#include <folly/logging/Init.h>
#include <folly/portability/GFlags.h>
#include <proxygen/httpserver/HTTPServerOptions.h>
#include <thrift/lib/cpp2/TrustedServerException.h>
#include <thrift/lib/cpp2/server/ThriftServer.h>
#include <thrift/lib/cpp2/transport/http2/common/HTTP2RoutingHandler.h>
#include <thrift/lib/cpp2/util/ScopedServerInterfaceThread.h>
#include <wangle/ssl/SSLContextConfig.h>

#include "thrift/lib/rust/client/examples/if/gen-cpp2/Example.h"

using facebook::rust::thrift::nativeclient::examples::Example;
using facebook::rust::thrift::nativeclient::examples::Failure;
using facebook::rust::thrift::nativeclient::examples::Refusal;

DEFINE_string(
    plaintext,
    "",
    "Where to listen in cleartext, for rocket and HTTP/2, as <ip>:<port>.");
DEFINE_string(tls, "", "Where to listen over TLS, as <ip>:<port>.");
DEFINE_string(unix_socket, "", "The unix socket to listen on over TLS.");
DEFINE_string(tls_cert, "", "PEM holding the server certificate.");
DEFINE_string(tls_key, "", "PEM holding the server private key.");
DEFINE_string(tls_ca, "", "PEM holding the CA that signs client certificates.");

FOLLY_INIT_LOGGING_CONFIG(".=WARNING");

namespace {

constexpr std::chrono::milliseconds kWordDelay{200};
constexpr std::chrono::seconds kStall{1};

class Handler : public apache::thrift::ServiceHandler<Example> {
 public:
  struct Tally : apache::thrift::ServiceHandler<Example>::TallyIf {
    int64_t sync_add(int64_t amount) override {
      total += amount;
      return total;
    }

    int64_t total{0};
  };

  std::unique_ptr<TallyIf> createTally() override {
    return std::make_unique<Tally>();
  }

  void sync_echo(
      std::string& out, std::unique_ptr<std::string> message) override {
    out = std::move(*message);
  }

  apache::thrift::ServerStream<std::string> sync_words(
      std::unique_ptr<std::string> line) override {
    return folly::coro::co_invoke(
        [words = std::istringstream(
             *line)]() mutable -> folly::coro::AsyncGenerator<std::string&&> {
          std::string word;
          while (words >> word) {
            co_await folly::coro::sleep(kWordDelay);
            co_yield std::move(word);
          }
        });
  }

  apache::thrift::SinkConsumer<std::string, int64_t> sync_count() override {
    return {
        [](folly::coro::AsyncGenerator<std::string&&> items)
            -> folly::coro::Task<int64_t> {
          int64_t count = 0;
          while (co_await items.next()) {
            ++count;
          }
          co_return count;
        }};
  }

  apache::thrift::StreamTransformation<std::string, std::string> sync_shout()
      override {
    return {
        [](folly::coro::AsyncGenerator<std::string&&> items)
            -> folly::coro::AsyncGenerator<std::string&&> {
          while (auto item = co_await items.next()) {
            std::string loud = std::move(*item);
            std::transform(
                loud.begin(),
                loud.end(),
                loud.begin(),
                [](unsigned char letter) {
                  return static_cast<char>(std::toupper(letter));
                });
            co_yield std::move(loud);
          }
        }};
  }

  folly::coro::Task<void> co_fail(Failure how) override {
    switch (how) {
      case Failure::REFUSE: {
        Refusal refusal;
        refusal.reason() = "asked to refuse";
        throw refusal;
      }
      case Failure::CRASH:
        throw std::runtime_error("asked to crash");
      case Failure::SHED:
        throw apache::thrift::TrustedServerException::appOverloadError(
            "asked to shed load");
      case Failure::STALL:
        co_await folly::coro::sleep(kStall);
        co_return;
    }
    throw std::invalid_argument("no such failure");
  }
};

folly::SocketAddress inet(const std::string& address) {
  folly::SocketAddress parsed;
  parsed.setFromIpPort(address);
  return parsed;
}

void configure(apache::thrift::ThriftServer& server) {
  server.addRoutingHandler(
      std::make_unique<apache::thrift::HTTP2RoutingHandler>(
          std::make_unique<proxygen::HTTPServerOptions>(),
          server.getThriftProcessor(),
          server));
}

void configureWithTls(apache::thrift::ThriftServer& server) {
  configure(server);

  auto ssl = std::make_shared<wangle::SSLContextConfig>();
  ssl->setCertificate(FLAGS_tls_cert, FLAGS_tls_key, "");
  ssl->clientCAFiles = {FLAGS_tls_ca};
  ssl->sessionContext = "nativeclient_example";
  ssl->setNextProtocols(**apache::thrift::ThriftServer::defaultNextProtocols());

  server.setSSLConfig(std::move(ssl));
  server.setSSLPolicy(apache::thrift::SSLPolicy::REQUIRED);
  server.setAllowPlaintextOnLoopback(false);
}

} // namespace

int main(int argc, char** argv) {
  sigset_t stopSignals;
  sigemptyset(&stopSignals);
  sigaddset(&stopSignals, SIGINT);
  sigaddset(&stopSignals, SIGTERM);
  ::pthread_sigmask(SIG_BLOCK, &stopSignals, nullptr);

  const folly::Init init(&argc, &argv);

  auto handler = std::make_shared<Handler>();
  try {
    const apache::thrift::ScopedServerInterfaceThread plaintext(
        handler, inet(FLAGS_plaintext), configure);
    const apache::thrift::ScopedServerInterfaceThread tls(
        handler, inet(FLAGS_tls), configureWithTls);
    ::unlink(FLAGS_unix_socket.c_str());
    const apache::thrift::ScopedServerInterfaceThread uds(
        handler,
        folly::SocketAddress::makeFromPath(FLAGS_unix_socket),
        configureWithTls);

    std::printf(
        "%u %u\n",
        static_cast<unsigned>(plaintext.getPort()),
        static_cast<unsigned>(tls.getPort()));
    std::fflush(stdout);

    int signal = 0;
    ::sigwait(&stopSignals, &signal);
  } catch (const std::exception& error) {
    std::fprintf(stderr, "example_server: %s\n", error.what());
    return 2;
  }
  ::unlink(FLAGS_unix_socket.c_str());
  return 0;
}
