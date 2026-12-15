/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#pragma once

#include <folly/File.h>
#include <folly/Synchronized.h>
#include <folly/Try.h>
#include <sys/stat.h>
#include <atomic>
#include <cerrno>
#include <chrono>
#include <condition_variable>
#include <memory>
#include <mutex>
#include <optional>
#include <string_view>
#include <thread>
#include <vector>

#include "eden/fs/fskit/rpc/FSKitRpcProtocol.h"
#include "eden/fs/inodes/FsChannel.h"
#include "eden/fs/inodes/InodeNumber.h"
#include "eden/fs/store/ObjectFetchContext.h"
#include "eden/fs/utils/ProcessAccessLog.h"

struct iovec;

namespace folly {
class CPUThreadPoolExecutor;
class IOBuf;
} // namespace folly

namespace facebook::eden {

class ProcessInfoCache;
class FSKitDispatcher;

class FSKitRpcChannel final : public FsChannel, public FsInvalidationChannel {
 public:
  /** The session that a channel built from FSKitChannelData resumes. */
  struct TakeoverState {
    uint32_t protocolVersion;
    uint64_t features;
    std::vector<uint8_t> unreadBytes;
    // This channel numbers its invalidations on from these, so the
    // extension needs no reset and an acknowledgement of a batch that the
    // previous channel sent is valid here.
    FSKitInvalidationSequences invalidationSequences{};
    FSKitRpcLimits limits{};
  };

  /**
   * At maximumInFlightRequests (at least 80), the reader still handles
   * acknowledgements and one-way reclaims. It holds the next ordinary
   * request and reads nothing behind it until an outstanding request finishes.
   */
  FSKitRpcChannel(
      folly::File socket,
      std::unique_ptr<FSKitDispatcher> dispatcher,
      std::shared_ptr<ProcessInfoCache> processInfoCache,
      std::chrono::nanoseconds peerTimeout,
      size_t numDispatchThreads,
      size_t maximumInFlightRequests,
      std::optional<TakeoverState> takeoverState = std::nullopt);

  void destroy() override;
  const char* getName() const override;
  [[nodiscard]] folly::Future<StopFuture> initialize() override;
  [[nodiscard]] folly::SemiFuture<folly::Unit> unmount(
      UnmountOptions options) override;
  bool takeoverStop() override;
  bool canTakeover(uint64_t protocolCapabilities) const override;
  const std::shared_ptr<ProcessAccessLog>& getProcessAccessLog() override;
  [[nodiscard]] ImmediateFuture<folly::Unit> waitForPendingWrites() override;
  [[nodiscard]] folly::coro::now_task<folly::Unit> co_waitForPendingWrites()
      override;
  [[nodiscard]] ImmediateFuture<folly::Unit> completeInvalidations() override;
  [[nodiscard]] folly::coro::now_task<folly::Unit> co_completeInvalidations()
      override;
  FsInvalidationChannel* getInvalidationChannel() override {
    return this;
  }
  void invalidateInode(InodeNumber ino, int64_t off, int64_t len) override;
  void invalidateEntry(InodeNumber parent, PathComponentPiece name) override;

 private:
  friend class FSKitRpcChannelTest;

  ~FSKitRpcChannel() override;

  class SessionReader;

  struct InFlightFinished {
    void operator()(FSKitRpcChannel* channel) const noexcept;
  };
  // Counts a request in requestsInFlight_ until it is destroyed.
  using InFlight = std::unique_ptr<FSKitRpcChannel, InFlightFinished>;

  struct Request {
    // Held from the read of the frame until the request is destroyed.
    // Declared first, so that it is given back last.
    InFlight inFlight;
    fskit::rpc::FrameHeader header;
    std::vector<uint8_t> payload;
    std::vector<uint8_t> raw;
    // What the request's handler fetches with; set before the handler runs.
    // A handler may move it into the continuation that uses it last.
    ObjectFetchContextPtr context;
  };

  // What a handler leaves for finishRequest() to send.
  struct Reply {
    std::string payload;
    // A payload written by hand, sent instead of `payload` when it is set.
    std::unique_ptr<uint8_t[]> encoded;
    size_t encodedLength{0};
    std::unique_ptr<folly::IOBuf> raw;
    uint32_t error{0};
    // The fs reference this reply hands to the extension. finishRequest()
    // returns it when the reply is not delivered.
    std::optional<InodeNumber> reference;
  };

  struct Invalidation {
    uint64_t sequence;
    InodeNumber inode;
    int64_t offset;
    int64_t length;
    std::optional<PathComponent> name;
  };

  struct InvalidationWaiter {
    uint64_t sequence;
    std::chrono::steady_clock::time_point deadline;
    folly::Promise<folly::Unit> promise;
  };

  struct InvalidationState {
    uint64_t nextSequence{1};
    uint64_t lastSentSequence{0};
    uint64_t highestAcknowledgedSequence{0};
    // Set by closeFences(): completeInvalidations() fails at once.
    bool fencesClosed{false};
    bool stopped{false};
    std::vector<Invalidation> pending;
    std::vector<InvalidationWaiter> waiters;
  };

  void processSession();
  void waitForRequests();
  void waitForRequestsInFlight(size_t count);
  void serveRequest(std::unique_ptr<Request> request);
  ImmediateFuture<Reply> handleOperation(Request& request);
  void finishRequest(const Request& request, folly::Try<Reply> result) noexcept;
  void dispatchRequest(Request request);
  void handleHello(const Request& request);
  void handlePing(const Request& request);
  ImmediateFuture<Reply> handleGetAttributes(const Request& request);
  ImmediateFuture<Reply> handleSetAttributes(const Request& request);
  ImmediateFuture<Reply> handleLookup(const Request& request);
  ImmediateFuture<Reply> handleVerifyRoot(const Request& request);
  ImmediateFuture<Reply> handleReadDirectory(const Request& request);
  ImmediateFuture<Reply> handleReadLink(Request& request);
  ImmediateFuture<Reply> handleRead(Request& request);
  ImmediateFuture<Reply> handleWrite(Request& request);
  ImmediateFuture<Reply> handleCreate(const Request& request);
  ImmediateFuture<Reply> handleMkdir(const Request& request);
  ImmediateFuture<Reply> handleSymlink(const Request& request);
  ImmediateFuture<Reply> handleMakeSocket(const Request& request);
  ImmediateFuture<Reply> handleRemove(const Request& request, bool directory);
  ImmediateFuture<Reply> handleRename(const Request& request);
  void handleReclaim(const Request& request);
  void handleInvalidationAck(const Request& request);
  void closeFences();
  std::optional<FSKitInvalidationSequences> stopInvalidationsForHandOver();
  Reply createReply(
      InodeNumber child,
      const struct stat& childAttributes,
      const struct stat& parentAttributes);
  void sendResponse(
      const fskit::rpc::FrameHeader& request,
      std::string_view payload,
      uint32_t error = 0,
      const folly::IOBuf* raw = nullptr);
  void writeFrame(const iovec* buffers, size_t count);
  void requestStop();
  // With `handOver`, gives the session to the channel that gets the socket.
  void finishSession(std::optional<FSKitInvalidationSequences> handOver);
  void invalidationFlushLoop();
  void invalidationDeadlineLoop();
  void wakeInvalidationFlush();
  void flushPendingInvalidations();
  void sendInvalidationBatch(std::vector<Invalidation> invalidations);
  std::optional<std::chrono::steady_clock::time_point>
  nextAcknowledgementDeadline() const;
  void failExpiredAcknowledgements();
  /**
   * Stops the invalidation queue and fails its fences with `error`. With
   * `onlyExpired`, does so only if the oldest fence is past its deadline.
   * Returns whether this call stopped the queue.
   */
  bool failInvalidations(int error = EIO, bool onlyExpired = false);

  folly::File socket_;
  std::unique_ptr<FSKitDispatcher> dispatcher_;
  std::shared_ptr<ProcessAccessLog> processAccessLog_;
  std::chrono::nanoseconds peerTimeout_;
  std::optional<TakeoverState> takeoverState_;
  folly::Promise<FsStopDataPtr> stopPromise_;
  std::thread sessionThread_;
  std::thread invalidationFlushThread_;
  std::thread invalidationDeadlineThread_;
  std::mutex invalidationFlushMutex_;
  std::condition_variable invalidationFlushCv_;
  std::condition_variable invalidationDeadlineCv_;
  bool invalidationFlushWake_{false};
  bool invalidationFlushStop_{false};
  std::unique_ptr<folly::CPUThreadPoolExecutor> dispatchPool_;
  // Created by initialize() before the threads start. The session thread
  // reads through it, and takeoverStop() interrupts it.
  std::unique_ptr<SessionReader> reader_;
  // Requests read and not yet destroyed, and the limit on them. The count is
  // over the limit only while the reader waits with a request in hand.
  // TODO: use FsChannel's limiter instead to share code with FUSE and NFS.
  std::atomic<size_t> requestsInFlight_{0};
  size_t maximumRequestsInFlight_{0};
  const size_t dispatchThreadCount_;
  // Set while the session thread waits in waitForRequestsInFlight().
  std::atomic<bool> inFlightWaiter_{false};
  std::mutex inFlightMutex_;
  std::condition_variable inFlightCondition_;
  std::mutex writeMutex_;
  std::mutex invalidationSendMutex_;
  folly::Synchronized<InvalidationState> invalidations_;
  std::atomic<bool> stopRequested_{false};
  std::atomic<bool> helloComplete_{false};
  std::atomic<uint32_t> negotiatedFrameBytes_{fskit::rpc::kMaximumFrameBytes};
  std::atomic<uint32_t> negotiatedReadBytes_{fskit::rpc::kMaximumReadBytes};
  std::atomic<uint32_t> negotiatedWriteBytes_{fskit::rpc::kMaximumWriteBytes};
  std::atomic<uint64_t> negotiatedFeatures_{0};
  std::atomic<bool> takeoverRequested_{false};
  std::atomic<bool> sessionFinished_{false};
};

} // namespace facebook::eden
