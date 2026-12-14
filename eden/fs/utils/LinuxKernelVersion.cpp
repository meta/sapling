/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#include "eden/fs/utils/LinuxKernelVersion.h"

#include <cctype>
#include <cerrno>
#include <charconv>
#include <stdexcept>
#include <system_error>

#ifdef __linux__
#include <sys/utsname.h>
#endif

namespace facebook::eden {

namespace {

bool parseUint32(const char*& p, const char* end, uint32_t& out) {
  if (p >= end || !std::isdigit(static_cast<unsigned char>(*p))) {
    return false;
  }
  auto [ptr, ec] = std::from_chars(p, end, out);
  if (ec != std::errc{}) {
    return false;
  }
  p = ptr;
  return true;
}

} // namespace

LinuxKernelVersion parseLinuxKernelVersion(folly::StringPiece release) {
  const char* p = release.data();
  const char* end = release.data() + release.size();
  uint32_t major = 0;
  uint32_t minor = 0;
  uint32_t patch = 0;

  if (!parseUint32(p, end, major) || p >= end || *p != '.') {
    throw std::invalid_argument("invalid Linux kernel release");
  }
  ++p;
  if (!parseUint32(p, end, minor)) {
    throw std::invalid_argument("invalid Linux kernel release");
  }
  if (p < end && *p == '.') {
    const char* patchStart = p + 1;
    if (patchStart < end &&
        std::isdigit(static_cast<unsigned char>(*patchStart))) {
      p = patchStart;
      if (!parseUint32(p, end, patch)) {
        throw std::invalid_argument("invalid Linux kernel release");
      }
    }
  }

  return LinuxKernelVersion{major, minor, patch, release.str()};
}

LinuxKernelVersion getRunningLinuxKernelVersion() {
#ifdef __linux__
  struct utsname name{};
  if (uname(&name) != 0) {
    throw std::system_error(
        errno,
        std::generic_category(),
        "failed to inspect Linux kernel version");
  }
  return parseLinuxKernelVersion(name.release);
#else
  throw std::runtime_error("Linux kernel version is only available on Linux");
#endif
}

} // namespace facebook::eden
