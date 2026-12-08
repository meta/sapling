/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#pragma once

#include <folly/File.h>
#include <sys/stat.h>
#include <atomic>
#include <chrono>
#include <memory>
#include <mutex>
#include <string_view>
#include <thread>
#include <vector>

#include "eden/fs/fskit/rpc/FSKitRpcProtocol.h"
#include "eden/fs/inodes/FsChannel.h"
#include "eden/fs/inodes/InodeNumber.h"
#include "eden/fs/utils/ProcessAccessLog.h"

struct iovec;

namespace folly {
class CPUThreadPoolExecutor;
class IOBuf;
} // namespace folly

namespace facebook::eden {

class ProcessInfoCache;
class FSKitDispatcher;

class FSKitRpcChannel final : public FsChannel {
 public:
  FSKitRpcChannel(
      folly::File socket,
      std::unique_ptr<FSKitDispatcher> dispatcher,
      std::shared_ptr<ProcessInfoCache> processInfoCache,
      std::chrono::nanoseconds peerTimeout);

  void destroy() override;
  const char* getName() const override;
  [[nodiscard]] folly::Future<StopFuture> initialize() override;
  [[nodiscard]] folly::SemiFuture<folly::Unit> unmount(
      UnmountOptions options) override;
  bool takeoverStop() override;
  const std::shared_ptr<ProcessAccessLog>& getProcessAccessLog() override;
  [[nodiscard]] ImmediateFuture<folly::Unit> waitForPendingWrites() override;
  [[nodiscard]] folly::coro::now_task<folly::Unit> co_waitForPendingWrites()
      override;
  [[nodiscard]] ImmediateFuture<folly::Unit> completeInvalidations() override;
  [[nodiscard]] folly::coro::now_task<folly::Unit> co_completeInvalidations()
      override;

 private:
  ~FSKitRpcChannel() override;

  class SessionReader;

  struct Request {
    fskit::rpc::FrameHeader header;
    std::vector<uint8_t> payload;
    std::vector<uint8_t> raw;
  };

  void processSession();
  void dispatchRequest(Request request);
  void handleHello(const Request& request);
  void handlePing(const Request& request);
  void handleGetAttributes(const Request& request);
  void handleSetAttributes(const Request& request);
  void handleLookup(const Request& request);
  void handleVerifyRoot(const Request& request);
  void handleReadDirectory(const Request& request);
  void handleReadLink(const Request& request);
  void handleRead(const Request& request);
  void handleWrite(Request& request);
  void handleFsync(const Request& request);
  void handleCreate(const Request& request);
  void handleMkdir(const Request& request);
  void handleSymlink(const Request& request);
  void handleMakeSocket(const Request& request);
  void handleRemove(const Request& request, bool directory);
  void handleRename(const Request& request);
  void handleReclaim(const Request& request);
  void sendCreateResponse(
      const Request& request,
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
  void finishSession();

  folly::File socket_;
  std::unique_ptr<FSKitDispatcher> dispatcher_;
  std::shared_ptr<ProcessAccessLog> processAccessLog_;
  std::chrono::nanoseconds peerTimeout_;
  folly::Promise<FsStopDataPtr> stopPromise_;
  std::thread sessionThread_;
  std::unique_ptr<folly::CPUThreadPoolExecutor> dispatchPool_;
  // Created and used by the session thread.
  std::unique_ptr<SessionReader> reader_;
  std::mutex writeMutex_;
  std::atomic<bool> stopRequested_{false};
  std::atomic<bool> helloComplete_{false};
  std::atomic<uint32_t> negotiatedFrameBytes_{fskit::rpc::kMaximumFrameBytes};
  std::atomic<uint32_t> negotiatedReadBytes_{fskit::rpc::kMaximumReadBytes};
  std::atomic<uint32_t> negotiatedWriteBytes_{fskit::rpc::kMaximumWriteBytes};
  std::atomic<bool> sessionFinished_{false};
};

} // namespace facebook::eden
