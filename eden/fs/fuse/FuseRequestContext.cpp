/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#ifndef _WIN32

#include "eden/fs/fuse/FuseRequestContext.h"

#include <cerrno>

#include <folly/logging/xlog.h>

#include "eden/common/utils/SystemError.h"
#include "eden/fs/fuse/FuseChannel.h"
#include "eden/fs/fuse/FuseTransport.h"
#include "eden/fs/notifications/Notifier.h"
#include "eden/fs/telemetry/EdenErrorInfoBuilder.h"
#include "eden/fs/telemetry/ErrorLogger.h"

using namespace folly;

namespace facebook::eden {

namespace {
// Returns true if a FUSE errno is an unexpected error worth logging to
// perfpipe_edenfs_errors.
constexpr bool shouldLogFuseError(int errnum) {
  return errnum == EIO || errnum == ENOSPC || errnum == EROFS ||
      errnum == EDQUOT || errnum == ENOMEM || errnum == ENFILE ||
      errnum == EMFILE;
}
} // namespace

FuseRequestContext::FuseRequestContext(
    FuseChannel* channel,
    const FuseTransport& source,
    const fuse_in_header& fuseHeader)
    : RequestContext(
          channel->getProcessAccessLog(),
          channel->getEdenFsEventsLogger(),
          channel->getLongRunningFSRequestThreshold(),
          makeRefPtr<FuseObjectFetchContext>(
              ProcessId{fuseHeader.pid},
              fuseHeader.opcode)),
      channel_(channel),
      source_(source),
      fuseHeader_(fuseHeader) {}

bool FuseObjectFetchContext::claimReply() {
  // A positive lookup claims twice, before it takes the reference and again
  // when it replies; the load spares the second claim a locked instruction.
  auto state = replyState_.load(std::memory_order_acquire);
  if (state == ReplyState::Unclaimed &&
      replyState_.compare_exchange_strong(
          state, ReplyState::Handler, std::memory_order_acq_rel)) {
    return true;
  }
  return state == ReplyState::Handler;
}

bool FuseObjectFetchContext::claimFsReply(uint64_t inode) {
  if (!claimReply()) {
    return false;
  }
  referencedInode_ = inode;
  return true;
}

bool FuseObjectFetchContext::claimErrorReply() {
  auto state = ReplyState::Unclaimed;
  return replyState_.compare_exchange_strong(
      state, ReplyState::Error, std::memory_order_acq_rel);
}

fuse_in_header FuseRequestContext::stealReqWithResult(int64_t result) {
  if (!fuseFetchContext().claimReply() || result_.has_value()) {
    throw std::runtime_error("req_ has been released");
  }
  result_ = result;
  return fuseHeader_;
}

const fuse_in_header& FuseRequestContext::getReq() const {
  if (result_.has_value()) {
    throw std::runtime_error("req_ has been released");
  }
  return fuseHeader_;
}

void FuseRequestContext::handleError(
    const folly::exception_wrapper& error,
    Notifier* FOLLY_NULLABLE notifier) {
  const auto* err = error.get_exception<std::exception>();
  if (!err) {
    return handleError(std::runtime_error{"unknown exception type"}, notifier);
  }
  int errnum = EIO;
  if (error.is_compatible_with<folly::FutureTimeout>()) {
    errnum = ETIMEDOUT;
    XLOGF_EVERY_MS(
        WARN, 1000, "FUSE request timed out: {}", folly::exceptionStr(*err));
  } else {
    XLOG(DBG5, folly::exceptionStr(*err));
    const auto* systemErr = error.get_exception<std::system_error>();
    if (systemErr && isErrnoError(*systemErr)) {
      errnum = systemErr->code().value();
    }
    if (shouldLogFuseError(errnum)) {
      auto info = EdenErrorInfo::fuse(
          ErrorArg::fromExceptionWithoutTrace(*err),
          fuseHeader_.nodeid,
          channel_->getMountPath());
      if (systemErr) {
        info.withErrorCode(errnum);
      }
      channel_->getErrorLogger().log(std::move(info));
    }
  }

  // Never retry a transport write. The channel handles a claimed inode
  // separately if the handler failed before trying to send it.
  if (handlerClaimedReply()) {
    return;
  }
  XCHECK(errnum >= 0) << "errno values are positive";
  result_ = -errnum;
  channel_->replyError(source_, fuseHeader_, errnum);
  if (notifier) {
    notifier->showNetworkNotification(*err);
  }
}

void FuseRequestContext::replyError(int err) {
  XCHECK(err >= 0) << "errno values are positive";
  channel_->replyError(source_, stealReqWithResult(-err), err);
}

void FuseRequestContext::replyNone() {
  source_.replyNone(*channel_, stealReqWithResult(0));
}

} // namespace facebook::eden

#endif
