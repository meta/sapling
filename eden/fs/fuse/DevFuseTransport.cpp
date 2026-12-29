/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#ifndef _WIN32

#include "eden/fs/fuse/DevFuseTransport.h"

#include "eden/common/utils/SystemError.h"
#include "eden/fs/fuse/FuseChannel.h"

#include <folly/ScopeGuard.h>
#include <folly/logging/xlog.h>
#include <folly/portability/Asm.h>

#include <fcntl.h>
#include <poll.h>
#include <unistd.h>
#include <cerrno>
#include <chrono>
#include <limits>

namespace facebook::eden {

namespace {
int fcntlRetry(int fd, int command, int flags = 0) {
  int result;
  do {
    result = fcntl(fd, command, flags);
  } while (result < 0 && errno == EINTR);
  return result;
}
} // namespace

int DevFuseTransport::makeNonBlocking(int fd) {
  const auto flags = fcntlRetry(fd, F_GETFL);
  if (flags < 0) {
    folly::throwSystemError("failed to read FUSE device flags");
  }
  if (fcntlRetry(fd, F_SETFL, flags | O_NONBLOCK) < 0) {
    folly::throwSystemError("failed to make FUSE reader nonblocking");
  }
  return flags;
}

void DevFuseTransport::restoreFlags(int fd, int flags) {
  if (fcntlRetry(fd, F_SETFL, flags) < 0) {
    XLOGF(
        ERR, "failed to restore FUSE device flags: {}", folly::errnoStr(errno));
  }
}

const char* DevFuseTransport::getName() const {
  return kDevFuseTransportName;
}

size_t DevFuseTransport::getWorkerThreadCount(size_t defaultThreadCount) const {
  return defaultThreadCount;
}

ssize_t DevFuseTransport::readInitPacket(int fd, void* buf, size_t size) const {
  return read(fd, buf, size);
}

void DevFuseTransport::processSession(FuseChannel& channel) {
  processSession(channel, -1, [] {});
}

void DevFuseTransport::processSession(
    FuseChannel& channel,
    int stopFd,
    folly::FunctionRef<void()> onReady) {
  std::vector<char> buf(channel.getTransportBufferSize());
  const auto fuseFd = channel.getFuseDeviceFd();
  int originalFlags = -1;
  if (stopFd >= 0) {
    // Poll readiness can disappear before read(), including when the kernel
    // removes an interrupted request. The read must not block after a stop.
    originalFlags = makeNonBlocking(fuseFd);
  }
  SCOPE_EXIT {
    if (originalFlags >= 0) {
      restoreFlags(fuseFd, originalFlags);
    }
  };
  // Save this for the sanity check later in the loop to avoid
  // additional syscalls on each loop iteration.
  auto myPid = getpid();
  const auto busyPoll = channel.getBusyPoll();
  auto& lastDispatchEndNs = channel.lastDispatchEndNs();
  const auto nowNs = [] {
    return std::chrono::duration_cast<std::chrono::nanoseconds>(
               std::chrono::steady_clock::now().time_since_epoch())
        .count();
  };
  // Poll only while a client is streaming requests: the request just served
  // has to have arrived within the poll window of the previous reply. A
  // sporadic request therefore costs a blocking read, not a spin.
  bool pollNext = false;
  onReady();

  while (!channel.isStopRequested()) {
    // Under io_uring the companion reader (stopFd >= 0) only sees what the
    // kernel still sends over /dev/fuse, such as FORGET, so it is not polled.
    if (pollNext && stopFd < 0) {
      // A serial client sends its next request microseconds after the
      // reply; polling for it briefly serves it without the sleep and
      // cross-CPU wakeup that a blocking read costs.
      // Each poll() takes the FUSE queue's spinlock, the same lock the
      // client's enqueue needs, so pause about a microsecond between polls
      // rather than hammering it.
      constexpr int kPausesBetweenPolls = 50;
      const auto deadline = std::chrono::steady_clock::now() + busyPoll;
      pollfd pfd{fuseFd, POLLIN, 0};
      while (poll(&pfd, 1, 0) == 0 &&
             std::chrono::steady_clock::now() < deadline &&
             !channel.isStopRequested()) {
        for (int i = 0; i < kPausesBetweenPolls; ++i) {
          folly::asm_volatile_pause();
        }
      }
    }
    pollNext = false;
    if (stopFd >= 0) {
      pollfd fds[] = {{fuseFd, POLLIN, 0}, {stopFd, POLLIN, 0}};
      if (poll(fds, 2, -1) < 0) {
        if (errno == EINTR) {
          continue;
        }
        folly::throwSystemError("failed to poll companion FUSE reader");
      }
      if (channel.isStopRequested()) {
        break;
      }
      if (fds[1].revents & (POLLERR | POLLHUP | POLLNVAL)) {
        throw std::runtime_error("companion FUSE reader wakeup fd failed");
      }
      if (fds[1].revents & POLLIN) {
        uint64_t value;
        ssize_t result;
        do {
          result = read(stopFd, &value, sizeof(value));
        } while (result < 0 && errno == EINTR);
        if (result < 0 && errno != EAGAIN) {
          folly::throwSystemError("failed to drain companion FUSE wakeup fd");
        }
        if (result >= 0 && static_cast<size_t>(result) != sizeof(value)) {
          throw std::runtime_error("short read from companion FUSE wakeup fd");
        }
      }
      if (fds[0].revents & POLLNVAL) {
        folly::throwSystemErrorExplicit(
            EBADF, "invalid device fd for companion FUSE reader");
      }
      if (!(fds[0].revents & (POLLIN | POLLHUP | POLLERR))) {
        continue;
      }
    }
    if (channel.isStopRequested()) {
      break;
    }
    // TODO: FUSE_SPLICE_READ allows using splice(2) here if we enable it.
    // We can look at turning this on once the main plumbing is complete.
    auto res = read(fuseFd, buf.data(), buf.size());
    if (res < 0) {
      int error = errno;
      if (channel.isStopRequested()) {
        break;
      }

      if (error == EINTR || error == EAGAIN) {
        // If we got interrupted by a signal while reading the next
        // fuse command, we will simply retry and read the next thing.
        continue;
      } else if (error == ENOENT) {
        // According to comments in the libfuse code:
        // ENOENT means the operation was interrupted; it's safe to restart
        continue;
      } else if (error == ENODEV) {
        // ENODEV means the filesystem was unmounted
        channel.logUnmountEventAndExit();
        break;
      } else {
        XLOGF(
            WARNING,
            "error reading from fuse channel: {}",
            folly::errnoStr(error));
        channel.requestSessionExitFromTransport(
            FuseChannel::StopReason::FUSE_READ_ERROR);
        break;
      }
    }

    const auto argSize = static_cast<size_t>(res);
    if (argSize < sizeof(fuse_in_header)) {
      if (argSize == 0) {
        // This code path is hit when a fake FUSE channel is closed in our unit
        // tests. On real FUSE channels we should get ENODEV to indicate that
        // the FUSE channel was shut down. However, in our unit tests that use
        // fake FUSE connections we cannot send an ENODEV error, and so we just
        // close the channel instead.
        channel.requestSessionExitFromTransport(
            FuseChannel::StopReason::UNMOUNTED);
      } else {
        // We got a partial FUSE header. This should not happen unless there is
        // a bug in the FUSE kernel code.
        XLOGF(
            ERR,
            "read truncated message from kernel fuse device: len={}",
            argSize);
        channel.requestSessionExitFromTransport(
            FuseChannel::StopReason::FUSE_TRUNCATED_REQUEST);
      }
      return;
    }

    const auto* header = reinterpret_cast<fuse_in_header*>(buf.data());
    const folly::ByteRange arg{
        reinterpret_cast<const uint8_t*>(header + 1),
        argSize - sizeof(fuse_in_header)};

    // A successfully dequeued FORGET cannot be retried, even if stop raced
    // with read(). Dispatch it before leaving the reader.
    if (busyPoll.count() > 0) {
      const auto last = lastDispatchEndNs.load(std::memory_order_relaxed);
      pollNext = last != 0 && nowNs() - last <= busyPoll.count();
    }
    channel.dispatchRequestFromTransport(*this, *header, arg, myPid);
    if (busyPoll.count() > 0) {
      lastDispatchEndNs.store(nowNs(), std::memory_order_relaxed);
    }
  }
}

void DevFuseTransport::replyError(
    FuseChannel& channel,
    const fuse_in_header& request,
    int errorCode) const {
  fuse_out_header err{};
  err.len = sizeof(err);
  err.error = -errorCode;
  err.unique = request.unique;
  XLOGF(
      DBG7,
      "replyError unique={} error={} {}",
      err.unique,
      errorCode,
      folly::errnoStr(errorCode));
  auto res = write(channel.getFuseDeviceFd(), &err, sizeof(err));
  if (res != sizeof(err)) {
    if (res < 0) {
      folly::throwSystemError("replyError: error writing to fuse device");
    } else {
      throw std::runtime_error("unexpected short write to FUSE device");
    }
  }
}

void DevFuseTransport::sendRawReply(
    FuseChannel& channel,
    const iovec iov[],
    size_t count) const {
  // Ensure that the length is set correctly
  XDCHECK_EQ(iov[0].iov_len, sizeof(fuse_out_header));
  const auto header = reinterpret_cast<fuse_out_header*>(iov[0].iov_base);
  header->len = 0;
  for (size_t i = 0; i < count; ++i) {
    header->len += iov[i].iov_len;
  }

  XDCHECK_LE(count, static_cast<size_t>(std::numeric_limits<int>::max()));
  const auto res =
      writev(channel.getFuseDeviceFd(), iov, static_cast<int>(count));
  const int err = errno;
  XLOGF(
      DBG7,
      "sendRawReply: unique={} header->len={} wrote={}",
      header->unique,
      header->len,
      res);

  if (res < 0) {
    if (err == ENOENT) {
      // Interrupted by a signal. We don't need to log this, but will
      // propagate it back to our caller.
    } else if (!channel.isFuseDeviceValidForWrites()) {
      XLOG(INFO, "error writing to fuse device: session closed");
    } else {
      XLOGF(WARNING, "error writing to fuse device: {}", folly::errnoStr(err));
    }
    folly::throwSystemErrorExplicit(err, "error writing to fuse device");
  }
}

} // namespace facebook::eden

#endif
