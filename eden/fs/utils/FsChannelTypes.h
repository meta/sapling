/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#pragma once

#include <folly/File.h>
#include <variant>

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
 * FSKit mounts (MountProtocol::FSKIT): the daemon end of the extension's
 * connected unix socket plus the negotiated RPC protocol version and feature
 * set, transferred like a FUSE mount's device fd.
 */
struct FSKitChannelData {
  folly::File fd;
  uint32_t protocolVersion;
  uint64_t features;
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
