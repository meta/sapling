/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#pragma once

#include <folly/File.h>
#include <variant>
#include <vector>

#ifndef _WIN32
#include "eden/fs/third-party/fuse_kernel_linux.h" // @manual
#endif

namespace facebook::eden {

#ifndef _WIN32
using FuseOpcode = decltype(std::declval<fuse_in_header>().opcode);
#endif

/**
 * Encapsulates the fuse device & connection information for a mount point.
 * This is the data that is required to be passed to a new process when
 * performing a graceful restart in order to re-establish the FuseChannel.
 */
struct FuseChannelData {
  folly::File fd;
#ifndef _WIN32
  fuse_init_out connInfo;
#endif
};

struct NfsChannelData {
  folly::File nfsdSocketFd;
};

struct ProjFsChannelData {
  // TODO fill this in with data to support takeover on windows
};

/**
 * Where the invalidation numbering of an FSKit session stands when the session
 * moves to another channel. Nothing is queued then, so `next` is
 * `lastSent + 1`.
 */
struct FSKitInvalidationSequences {
  uint64_t next{1};
  uint64_t lastSent{0};
  uint64_t acknowledged{0};
};

/** The largest frame, read and write that an FSKit session agreed at Hello. */
struct FSKitRpcLimits {
  uint32_t frameBytes;
  uint32_t readBytes;
  uint32_t writeBytes;
};

/**
 * FSKit mounts (MountProtocol::FSKIT): the daemon end of the extension's
 * connected unix socket plus the negotiated RPC protocol version and feature
 * set, transferred like a FUSE mount's device fd.
 */
struct FSKitChannelData {
  folly::File fd;
  uint32_t protocolVersion;
  uint64_t features;
  // What the reader received and did not read. It stops before the first
  // byte of a frame, so these bytes start with a frame.
  std::vector<uint8_t> unreadBytes{};
  FSKitInvalidationSequences invalidationSequences{};
  FSKitRpcLimits limits{};
};

/**
 * This header is platform- and FS-independent, implying we don't necessarily
 * know at the type level which filesystem type we're serializing in the
 * takeover protocol.
 *
 * FsChannel supports extracting and reconstructing from a generic
 * FsChannelInfo.
 */
using FsChannelInfo = std::variant<
    FuseChannelData,
    NfsChannelData,
    ProjFsChannelData,
    FSKitChannelData>;

} // namespace facebook::eden
