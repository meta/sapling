/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#pragma once

#include <folly/futures/Future.h>
#include <atomic>
#include <memory>
#include <utility>

#include "eden/common/os/ProcessId.h"
#include "eden/common/telemetry/RequestMetricsScope.h"
#include "eden/fs/fuse/FuseChannel.h"
#include "eden/fs/inodes/RequestContext.h"
#include "eden/fs/store/ImportPriority.h"
#include "eden/fs/store/ObjectFetchContext.h"
#include "eden/fs/utils/FsChannelTypes.h"
#include "eden/fs/utils/RequestPermitVendor.h"

namespace facebook::eden {

/**
 * Also records which side answers the FUSE request: its handler, or the
 * channel with an error when the handler failed or timed out. This lives here
 * because the dispatcher sees only this context, and a handler that outlives
 * its timeout still holds it.
 */
class FuseObjectFetchContext : public FsObjectFetchContext {
 public:
  FuseObjectFetchContext(ProcessId pid, uint32_t opcode)
      : pid_{pid}, opcode_{opcode} {}

  OptionalProcessId getClientPid() const override {
    return pid_;
  }

  std::optional<std::string_view> getCauseDetail() const override {
    return fuseOpcodeName(opcode_);
  }

  /**
   * Claims the reply for the request handler. Once claimed, the channel can no
   * longer answer the request with an error, such as after a timeout. Returns
   * false if it already did.
   */
  bool claimReply();

  // claimReply(), recording the inode the handler then takes a reference on.
  bool claimFsReply(uint64_t inode) override;

  // The inode of claimFsReply(). Read it only on the handler's side.
  std::optional<uint64_t> referencedInode() const {
    return referencedInode_;
  }

  /** Claims the reply for a channel error; false if the handler claimed it. */
  bool claimErrorReply();

  bool handlerClaimedReply() const {
    return replyState_.load(std::memory_order_acquire) == ReplyState::Handler;
  }

 private:
  enum class ReplyState : uint8_t { Unclaimed, Handler, Error };

  ProcessId pid_;
  uint32_t opcode_;
  std::atomic<ReplyState> replyState_{ReplyState::Unclaimed};
  std::optional<uint64_t> referencedInode_;
};

/**
 * Each FUSE request has a corresponding FuseRequestContext object that is
 * allocated at request start and deallocated when it finishes.
 *
 * Unless a member function indicates otherwise, FuseRequestContext may be used
 * from multiple threads, but only by one thread at a time.
 */
class FuseRequestContext : public RequestContext {
 public:
  explicit FuseRequestContext(
      FuseChannel* channel,
      const FuseTransport& source,
      const fuse_in_header& fuseHeader);

  FuseRequestContext(const FuseRequestContext&) = delete;
  FuseRequestContext& operator=(const FuseRequestContext&) = delete;
  FuseRequestContext(FuseRequestContext&&) = delete;
  FuseRequestContext& operator=(FuseRequestContext&&) = delete;

  /**
   * After sendReply or replyError, this returns the error code we returned to
   * the kernel, negated.
   *
   * After sendReplyWithInode, this returns the inode number that the kernel
   * will reference until it sends FORGET.
   */
  const std::optional<int64_t>& getResult() const {
    return result_;
  }

  /**
   * Returns the underlying fuse request, throwing an error if it has
   * already been released
   */
  const fuse_in_header& getReq() const;

  bool claimErrorReply() {
    return fuseFetchContext().claimErrorReply();
  }

  // Only the reply owner can safely log via the channel.
  void handleError(
      const folly::exception_wrapper& error,
      Notifier* FOLLY_NULLABLE notifier);

  void setDeferredPermit(std::unique_ptr<RequestPermit> permit) {
    deferredPermit_ = std::move(permit);
  }

  std::unique_ptr<RequestPermit> takeDeferredPermit() {
    return std::move(deferredPermit_);
  }

  template <typename... T>
  void sendReply(T&&... payload) {
    channel_->sendReply(
        source_, stealReqWithResult(0), std::forward<T>(payload)...);
  }

  /**
   * Same as sendReply, but is called when the kernel will take a reference to
   * the returned inode. The returned inode value will be logged to make trace
   * logs more useful.
   */
  template <typename... T>
  void sendReplyWithInode(uint64_t nodeid, T&&... payload) {
    channel_->sendReply(
        source_, stealReqWithResult(nodeid), std::forward<T>(payload)...);
  }

  // Reply with a negative errno value or 0 for success
  void replyError(int err);

  // Complete the request without a FUSE reply payload.
  void replyNone();

  /**
   * Whichever side sends the reply finishes a deferred request: the handler's
   * future if this is true, otherwise the reply chain, which sends the
   * channel's error replies. So a reply the handler claimed before its timeout
   * fired goes out before the session can complete, and a timeout reply
   * finishes the request without waiting for a handler that may be stuck.
   */
  bool handlerClaimedReply() const {
    return fuseFetchContext().handlerClaimedReply();
  }

  /**
   * Once the handler's future has completed: the inode of a reply the handler
   * claimed, and took a reference for, but failed before trying to send.
   */
  std::optional<uint64_t> unsentClaimedReply() const {
    return result_.has_value() ? std::nullopt
                               : fuseFetchContext().referencedInode();
  }

 private:
  // Claims the reply for the handler, records its result, and returns the
  // header. Throws if the channel already answered the request.
  fuse_in_header stealReqWithResult(int64_t result);

  FuseObjectFetchContext& fuseFetchContext() const {
    return static_cast<FuseObjectFetchContext&>(getFsObjectFetchContext());
  }

  // A losing continuation can retain the request indefinitely. Only the
  // winning continuation takes this permit, before finishing the request.
  std::unique_ptr<RequestPermit> deferredPermit_;
  FuseChannel* channel_;
  const FuseTransport& source_;
  const fuse_in_header fuseHeader_;

  // Written only by the side that claimed the reply, which also finishes the
  // request.
  std::optional<int64_t> result_;
};

} // namespace facebook::eden
