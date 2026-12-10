/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#include "eden/fs/privhelper/PrivHelperRollback.h"

#ifndef _WIN32
#include <folly/String.h>
#include <folly/logging/xlog.h>
#include <sys/stat.h>
#include <cerrno>

#ifdef __linux__
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <unistd.h>
#endif
#endif

namespace facebook::eden {

#ifdef _WIN32

bool disablePrivHelperHardening() {
  return false;
}

#else

namespace {

constexpr const char* kEdenSystemConfigDir{"/etc/eden"};
#ifdef __linux__
#ifndef SYS_faccessat2
#ifdef __NR_faccessat2
#define SYS_faccessat2 __NR_faccessat2
#elif defined(__x86_64__) || defined(__aarch64__)
#define SYS_faccessat2 439
#else
#error "faccessat2 syscall number is required"
#endif
#endif
#endif

bool isRootControlledPath(const char* path, mode_t fileType) {
  struct stat st{};
  if (lstat(path, &st) < 0) {
    const auto err = errno;
    if (err != ENOENT) {
      XLOGF(
          WARNING,
          "Cannot inspect {} for privhelper mount check: {}",
          path,
          folly::errnoStr(err));
    }
    return false;
  }

  if ((st.st_mode & S_IFMT) != fileType || st.st_uid != 0 ||
      (st.st_mode & (S_IWGRP | S_IWOTH)) != 0) {
    XLOGF(
        WARNING,
        "Ignoring privhelper mount check at {} because it is not root-controlled",
        path);
    return false;
  }

  return true;
}

#ifdef __linux__
bool lacksRequiredLinuxSyscalls() {
  // An invalid mode is rejected before pathname lookup on supporting kernels.
  const auto rc = syscall(SYS_faccessat2, -1, "", -1, 0);
  if (rc != -1 || errno != ENOSYS) {
    if (rc == -1 && errno != EINVAL) {
      XLOGF(
          WARNING,
          "faccessat2 availability probe failed: {}; keeping hardened mount checks",
          folly::errnoStr(errno));
    }
    return false;
  }
  // Seccomp can report ENOSYS for an implemented syscall.
  if (prctl(PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0) != 0 ||
      prctl(PR_GET_SECCOMP, 0, 0, 0, 0) != 0) {
    XLOG(
        WARNING,
        "faccessat2 returned ENOSYS but process-state checks did not permit "
        "automatic fallback; keeping hardened mount checks");
    return false;
  }
  XLOG(
      WARNING,
      "Disabling privhelper hardening because faccessat2 is unavailable");
  return true;
}
#endif

} // namespace

bool disablePrivHelperHardening() {
#ifdef __linux__
  // faccessat2 (Linux 5.8) is the newest syscall required by the hardened
  // paths; openat2 (5.6) and the fd-based mount APIs (5.2) predate it.
  // This is a proxy for the upstream-kernel baseline, not proof that every
  // required syscall is available or permitted.
  if (lacksRequiredLinuxSyscalls()) {
    return true;
  }
#endif

  // This is an emergency host-local rollback knob, so only root-controlled
  // filesystem state may disable the hardened request checks.
  return isRootControlledPath(kEdenSystemConfigDir, S_IFDIR) &&
      isRootControlledPath(kDisablePrivHelperHardeningPath, S_IFREG);
}

#endif

} // namespace facebook::eden
