/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#ifndef _WIN32

#include "eden/fs/takeover/TakeoverServer.h"

#include <chrono>

#include <folly/Exception.h>
#include <folly/Range.h>
#include <folly/SocketAddress.h>
#include <folly/futures/Future.h>
#include <folly/io/Cursor.h>
#include <folly/io/IOBuf.h>
#include <folly/io/async/EventBase.h>
#include <folly/logging/xlog.h>
#include <thrift/lib/cpp2/protocol/Serializer.h>

#include "eden/common/utils/FutureUnixSocket.h"
#include "eden/fs/takeover/TakeoverData.h"
#include "eden/fs/takeover/TakeoverHandler.h"
#include "eden/fs/utils/EventBaseState.h"

using apache::thrift::CompactSerializer;
using folly::AsyncServerSocket;
using folly::exceptionStr;
using folly::Future;
using folly::makeFuture;
using folly::SocketAddress;
using folly::Unit;

DEFINE_int32(
    pingReceiveTimeout,
    5,
    "Timeout for receiving ready ping from new process in seconds");

namespace facebook::eden {

namespace {

struct TakeoverRecoveryFiles {
  folly::File lockFile;
  folly::File thriftSocket;
  std::optional<folly::File> mountdServerSocket;
  std::vector<folly::File> mountPointSockets;
};

folly::File duplicateRecoveryFile(
    const folly::File& file,
    const char* description) {
  auto dupFd = ::dup(file.fd());
  folly::checkUnixError(
      dupFd, "error duplicating ", description, " during takeover recovery");
  return folly::File{dupFd, /* ownsFd */ true};
}

TakeoverRecoveryFiles duplicateTakeoverRecoveryFiles(const TakeoverData& data) {
  TakeoverRecoveryFiles recoveryFiles{
      duplicateRecoveryFile(data.lockFile, "takeover lock fd"),
      duplicateRecoveryFile(data.thriftSocket, "takeover thrift socket fd"),
      std::nullopt,
      {}};

  if (data.mountdServerSocket.has_value()) {
    recoveryFiles.mountdServerSocket = duplicateRecoveryFile(
        *data.mountdServerSocket, "takeover mountd socket fd");
  }

  recoveryFiles.mountPointSockets.reserve(data.mountPoints.size());
  for (const auto& mountPoint : data.mountPoints) {
    if (auto fuseData = std::get_if<FuseChannelData>(&mountPoint.channelInfo)) {
      recoveryFiles.mountPointSockets.emplace_back(duplicateRecoveryFile(
          fuseData->fd, "takeover mount point fuse socket fd"));
    } else if (
        auto nfsData = std::get_if<NfsChannelData>(&mountPoint.channelInfo)) {
      recoveryFiles.mountPointSockets.emplace_back(duplicateRecoveryFile(
          nfsData->nfsdSocketFd, "takeover mount point nfs socket fd"));
    } else if (
        auto fskitData =
            std::get_if<FSKitChannelData>(&mountPoint.channelInfo)) {
      recoveryFiles.mountPointSockets.emplace_back(duplicateRecoveryFile(
          fskitData->fd, "takeover mount point fskit socket fd"));
    } else {
      throw std::runtime_error("Unexpected Channel Type");
    }
  }

  return recoveryFiles;
}

void restoreTakeoverRecoveryFiles(
    TakeoverData& data,
    TakeoverRecoveryFiles&& recoveryFiles) {
  data.lockFile = std::move(recoveryFiles.lockFile);
  data.thriftSocket = std::move(recoveryFiles.thriftSocket);
  data.mountdServerSocket = std::move(recoveryFiles.mountdServerSocket);

  XCHECK_EQ(data.mountPoints.size(), recoveryFiles.mountPointSockets.size());
  auto recoverySocket = recoveryFiles.mountPointSockets.begin();
  for (auto& mountPoint : data.mountPoints) {
    XCHECK(recoverySocket != recoveryFiles.mountPointSockets.end());
    if (auto fuseData = std::get_if<FuseChannelData>(&mountPoint.channelInfo)) {
      fuseData->fd = std::move(*recoverySocket);
    } else if (
        auto nfsData = std::get_if<NfsChannelData>(&mountPoint.channelInfo)) {
      nfsData->nfsdSocketFd = std::move(*recoverySocket);
    } else if (
        auto fskitData =
            std::get_if<FSKitChannelData>(&mountPoint.channelInfo)) {
      fskitData->fd = std::move(*recoverySocket);
    } else {
      throw std::runtime_error("Unexpected Channel Type");
    }
    ++recoverySocket;
  }
  XCHECK(recoverySocket == recoveryFiles.mountPointSockets.end());
}

} // namespace

/**
 * ConnHandler handles a single connection received on the TakeoverServer
 * socket.
 */
class TakeoverServer::ConnHandler {
 public:
  ConnHandler(
      folly::EventBase* eventBase,
      TakeoverHandler* takeoverHandler,
      FaultInjector& faultInjector,
      folly::File socket,
      const std::set<int32_t>& supportedVersions,
      const uint64_t supportedCapabilities)
      : eventBase_{eventBase},
        takeoverHandler_{takeoverHandler},
        faultInjector_{faultInjector},
        supportedCapabilities_{supportedCapabilities},
        supportedVersions_{supportedVersions},
        state_{eventBase, eventBase, std::move(socket)} {}

  /**
   * start() begins processing data on this connection.
   *
   * Returns a Future that will complete successfully when this connection
   * finishes gracefully taking over the EdenServer's mount points.
   */
  [[nodiscard]] folly::Future<folly::Unit> start() noexcept;

 private:
  [[nodiscard]] folly::Future<folly::Unit> sendError(
      const folly::exception_wrapper& error);

  [[nodiscard]] folly::Future<folly::Unit> pingThenSendTakeoverData(
      TakeoverData&& data);

  [[nodiscard]] folly::Future<folly::Unit> sendTakeoverData(
      TakeoverData&& data);

  template <typename... Args>
  [[noreturn]] void fail(Args&&... args) {
    auto msg = folly::to<std::string>(std::forward<Args>(args)...);
    XLOGF(ERR, "takeover socket error: {}", msg);
    throw std::runtime_error(msg);
  }

  struct State {
    State(folly::EventBase* evb, folly::File socket)
        : socket{evb, std::move(socket)} {}

    // FutureUnixSocket must always be accessed on the EventBase.
    FutureUnixSocket socket;
    // Zero until the version query has been matched. serializeError() relies
    // on that to report a mismatch in a header any peer can decode.
    uint64_t protocolCapabilities = 0;
  };

  [[nodiscard]] folly::Future<folly::Unit> sendTakeoverDataMessage(
      State& state,
      UnixSocket::Message&& msg);
  [[nodiscard]] folly::Future<folly::Unit> sendTakeoverDataMessageInChunks(
      State& state,
      std::unique_ptr<folly::IOBuf> msgData);

  folly::EventBase* const eventBase_;
  TakeoverHandler* const takeoverHandler_;
  FaultInjector& faultInjector_;
  const uint64_t supportedCapabilities_;
  const std::set<int32_t>& supportedVersions_;
  EventBaseState<State> state_;
};

Future<Unit> TakeoverServer::ConnHandler::start() noexcept {
  // Check the remote endpoint's credentials.
  // We only allow transferring our mount points to another process
  // owned by the same user.
  auto& state = state_.get();
  auto uid = state.socket.getRemoteUID();
  if (uid != getuid()) {
    throwf<std::runtime_error>(
        "invalid takeover request from incorrect user: current UID={}, got request from UID {}",
        getuid(),
        uid);
  }

  // Check to see if we are speaking a compatible takeover protocol
  // version.  If not, error out so that we don't change any state.
  // The client should send us the version information, but clients
  // prior to the revision where this check was added will never send
  // us the version data.  We use a short timeout for receiving the
  // version data; in practice it will appear immediately or will
  // never be received.
  auto timeout = std::chrono::seconds(5);
  return state.socket.receive(timeout)
      .thenTry([this](folly::Try<UnixSocket::Message>&& msg) {
        if (msg.hasException()) {
          // most likely cause: timed out waiting for the client to
          // send the protocol version.  FutureUnixSocket::receiveTimeout()
          // will close the socket unconditionally, so we can't send
          // an error message back to the peer.  However, for the sake
          // of clarity in the control flow we bubble up the error
          // as if we could do that.
          XLOGF(
              ERR,
              "Exception while waiting for takeover version from "
              "the client.  Most likely reason is a client version "
              "mismatch, you may need to perform a full "
              "`eden shutdown ; eden daemon` restart to migrate. {}",
              folly::exceptionStr(msg.exception()));
          return folly::makeFuture<TakeoverData>(msg.exception());
        }

        auto query =
            CompactSerializer::deserialize<TakeoverVersionQuery>(&msg->data);

        auto supported = TakeoverData::computeCompatibleVersion(
            *query.versions(), this->supportedVersions_);

        if (!supported.has_value()) {
          auto clientVersionList = folly::join(", ", *query.versions());
          auto serverVersionList = folly::join(", ", this->supportedVersions_);

          throwf<std::runtime_error>(
              "The client and the server do not share a common "
              "takeover protocol implementation.  Use "
              "`eden shutdown ; eden daemon` to migrate.  "
              "clientVersions=[{}], serverVersions=[{}]",
              clientVersionList,
              serverVersionList);
        }

        auto& currentState = state_.get();
        currentState.protocolCapabilities =
            TakeoverData::computeCompatibleCapabilities(
                *query.capabilities(), supportedCapabilities_);
        XLOGF(
            DBG7,
            "Protocol version: {}; Protocol Capabilities: {}",
            supported.value(),
            currentState.protocolCapabilities);

        // When the peer supports every capability, a mount still starting
        // can finish its handshake during the shutdown's request grace period.
        if (currentState.protocolCapabilities != supportedCapabilities_) {
          takeoverHandler_->validateTakeoverCapabilities(
              currentState.protocolCapabilities);
        }
        return takeoverHandler_->startTakeoverShutdown(
            query.force().value_or(false),
            query.onlyIfIdle().value_or(false),
            currentState.protocolCapabilities);
      })
      .via(eventBase_)
      .thenTry([this](folly::Try<TakeoverData>&& data) {
        if (!data.hasValue()) {
          return sendError(data.exception());
        }
        XLOGF(DBG7, "sending ready ping to takeover client");
        return pingThenSendTakeoverData(std::move(data.value()));
      });
}

Future<Unit> TakeoverServer::ConnHandler::sendError(
    const folly::exception_wrapper& error) {
  XLOGF(
      ERR,
      "error while performing takeover shutdown: {}",
      folly::exceptionStr(error));
  auto& state = state_.get();
  if (state.socket) {
    // Send the error to the client.
    return state.socket.send(
        TakeoverData::serializeError(state.protocolCapabilities, error));
  }
  // Socket was closed (likely by a receive timeout above), so don't
  // try to send again in here lest we break; instead just pass up
  // the error.
  return makeFuture<Unit>(error);
}

Future<Unit> TakeoverServer::ConnHandler::pingThenSendTakeoverData(
    TakeoverData&& data) {
  // Send a message to ping the takeover client process.
  // This ensures that the client is still connected and ready to receive data.
  // If the client disconnected while we were pausing our checkout mounts and
  // preparing the takeover, we want to resume our mounts rather than trying to
  // transfer them to the now-disconnected process.
  UnixSocket::Message msg;
  msg.data = TakeoverData::serializePing();

  auto& state = state_.get();

  return state.socket.send(std::move(msg))
      .thenValue([this](auto&&) {
        // Wait for the ping reply. Here we just give it a few seconds to
        // respond.
        return faultInjector_.checkAsync("takeover", "ping_receive").semi();
      })
      .via(eventBase_)
      .thenValue([this](auto&&) {
        auto timeout = std::chrono::seconds(FLAGS_pingReceiveTimeout);
        auto& currentState = state_.get();
        return currentState.socket.receive(timeout);
      })
      .thenTry([this, data = std::move(data)](
                   folly::Try<UnixSocket::Message>&& msg) mutable {
        if (msg.hasException()) {
          // If we got an exception on sending or receiving here, we should
          // bubble up an exception and recover.

          // We must save the original takeoverComplete promise
          // since we will move the TakeoverData into the takeoverComplete
          // promise and the EdenServer waits on this to be fulfilled to
          // determine to recover or not
          auto takeoverPromise = std::move(data.takeoverComplete);
          takeoverPromise.setValue(std::move(data));

          return makeFuture<Unit>(std::move(msg).exception());
        }
        return sendTakeoverData(std::move(data));
      });
}

Future<Unit> TakeoverServer::ConnHandler::sendTakeoverData(
    TakeoverData&& data) {
  // Before sending the takeover data, we must close the server's
  // local and backing store. This is important for ensuring the RocksDB
  // lock is released so the client can take over.
  takeoverHandler_->closeStorage();

  auto& state = state_.get();
  // Takeover transfers can be tens of MB and include many FDs, so allow a
  // longer send timeout here. At the time of writing, the default timeout
  // is 250ms.
  state.socket.setSendTimeout(std::chrono::seconds{5});

  UnixSocket::Message msg;
  std::optional<TakeoverRecoveryFiles> recoveryFiles;
  try {
    // Possibly simulate a takeover error during data transfer
    // for testing purposes.
    faultInjector_.check("takeover", "error during send");
    // serialize() moves the takeover FDs into msg.files. Keep dup()ed copies so
    // the old daemon can still recover if the handoff fails mid-transfer.
    recoveryFiles.emplace(duplicateTakeoverRecoveryFiles(data));
    data.serialize(state.protocolCapabilities, msg);
    for (auto& file : msg.files) {
      XLOGF(DBG7, "sending fd for takeover: {}", file.fd());
    }
  } catch (...) {
    auto ew = folly::exception_wrapper{std::current_exception()};
    if (recoveryFiles) {
      restoreTakeoverRecoveryFiles(data, std::move(*recoveryFiles));
    }
    auto takeoverPromise = std::move(data.takeoverComplete);
    takeoverPromise.setValue(std::move(data));
    return state.socket.send(
        TakeoverData::serializeError(state.protocolCapabilities, ew));
  }

  XLOGF(
      INFO,
      "Sending takeover data to new process: {} bytes",
      msg.data.computeChainDataLength());

  return sendTakeoverDataMessage(state, std::move(msg))
      .thenTry([takeoverData = std::move(data),
                recoveryFiles = std::move(recoveryFiles).value()](
                   folly::Try<Unit>&& sendResult) mutable {
        auto takeoverPromise = std::move(takeoverData.takeoverComplete);
        if (sendResult.hasException()) {
          XLOGF(
              ERR,
              "takeover send failed, recovering: {}",
              sendResult.exception().what());
          restoreTakeoverRecoveryFiles(takeoverData, std::move(recoveryFiles));
          takeoverPromise.setValue(std::move(takeoverData));
        } else {
          // Set an uninitialized optional here to avoid an attempted recovery
          takeoverPromise.setValue(std::nullopt);
        }
      });
}

Future<Unit> TakeoverServer::ConnHandler::sendTakeoverDataMessage(
    State& state,
    UnixSocket::Message&& msg) {
  UnixSocket::Message firstChunkFlagMsg;
  firstChunkFlagMsg.data = TakeoverData::serializeFirstChunk();

  return state.socket.send(std::move(firstChunkFlagMsg))
      .thenValue([this, msg = std::move(msg), &state](auto&&) mutable {
        XLOGF(DBG7, "first chunk FLAG msg sent");

        // Create a new message with the first chunk
        // Only the first chunk of message has msg.files
        // The rest of the chunks will have empty msg.files
        UnixSocket::Message firstChunkMsgWithFiles{
            msg.data.cloneOneAsValue(), std::move(msg.files)};

        return state.socket.send(std::move(firstChunkMsgWithFiles))
            .thenValue([this, msg = std::move(msg), &state](auto&&) mutable {
              return sendTakeoverDataMessageInChunks(
                  state, std::make_unique<folly::IOBuf>(msg.data));
            });
      })
      .thenValue([&state](auto&&) mutable {
        UnixSocket::Message lastChunkMsg;
        lastChunkMsg.data = TakeoverData::serializeLastChunk();
        return state.socket.send(std::move(lastChunkMsg));
      });
}

Future<Unit> TakeoverServer::ConnHandler::sendTakeoverDataMessageInChunks(
    State& state,
    std::unique_ptr<folly::IOBuf> msgData) {
  // Pop the first chunk from the msgData because it was already sent
  msgData = msgData->pop();
  if (!msgData) {
    return folly::makeFuture();
  }

  // Create a new message chunk. Note: these message chunks don't have files
  UnixSocket::Message chunkMsg(std::move(*(msgData->cloneOne())));
  return state.socket
      .send(std::move(chunkMsg))
      // Recursively send the rest of the data
      .thenValue([this, msgData = std::move(msgData), &state](auto&&) mutable {
        return sendTakeoverDataMessageInChunks(state, std::move(msgData));
      })
      .thenError([](folly::exception_wrapper&& ew) {
        XLOGF(ERR, "error while sending takeover data chunks: {}", ew.what());
        return folly::makeFuture<Unit>(std::move(ew));
      });
}

TakeoverServer::TakeoverServer(
    folly::EventBase* eventBase,
    AbsolutePathPiece socketPath,
    TakeoverHandler* handler,
    FaultInjector* faultInjector,
    const std::set<int32_t>& supportedVersions,
    const uint64_t supportedCapabilities)
    : eventBase_{eventBase},
      handler_{handler},
      socketPath_{socketPath},
      faultInjector_(*faultInjector),
      supportedCapabilities_{supportedCapabilities},
      supportedVersions_{supportedVersions} {
  start();
}

TakeoverServer::~TakeoverServer() = default;

void TakeoverServer::start() {
  // Build the address for the takeover socket.
  SocketAddress address;
  address.setFromPath(socketPath_.view());

  // Remove any old file at this path, so we can bind to it.
  auto rc = unlink(socketPath_.value().c_str());
  if (rc != 0 && errno != ENOENT) {
    folly::throwSystemError("error removing old takeover socket");
  }

  socket_.reset(new AsyncServerSocket{eventBase_});
  socket_->bind(address);
  socket_->listen(/* backlog */ 1024);
  socket_->addAcceptCallback(this, nullptr);
  socket_->startAccepting();
}

void TakeoverServer::connectionAccepted(
    folly::NetworkSocket fdNetworkSocket,
    const folly::SocketAddress& /* clientAddr */,
    AcceptInfo /* info */) noexcept {
  int fd = fdNetworkSocket.toFd();

  folly::File socket(fd, /* ownsFd */ true);
  std::unique_ptr<ConnHandler> handler;
  try {
    handler.reset(new ConnHandler{
        eventBase_,
        handler_,
        faultInjector_,
        std::move(socket),
        supportedVersions_,
        supportedCapabilities_});
  } catch (const std::exception& ex) {
    XLOGF(
        ERR,
        "error allocating connection handler for new takeover "
        "connection: {}",
        exceptionStr(ex));
    return;
  }

  XLOGF(INFO, "takeover socket connection received");
  auto* handlerRawPtr = handler.get();
  folly::makeFutureWith([&] { return handlerRawPtr->start(); })
      .thenError([](const folly::exception_wrapper& ew) {
        XLOGF(
            ERR,
            "error processing takeover connection request: {}",
            folly::exceptionStr(ew));
      })
      .ensure([h = std::move(handler)] {});
}

void TakeoverServer::acceptError(folly::exception_wrapper ex) noexcept {
  XLOGF(ERR, "accept() error on takeover socket: {}", exceptionStr(ex));
}
} // namespace facebook::eden

#endif
