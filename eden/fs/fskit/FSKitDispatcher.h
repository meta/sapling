/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#pragma once

#include <sys/stat.h>
#include <memory>
#include <string>
#include <tuple>
#include <vector>

#include "eden/common/utils/FileOffset.h"
#include "eden/common/utils/ImmediateFuture.h"
#include "eden/common/utils/PathFuncs.h"
#include "eden/common/utils/RefPtr.h"
#include "eden/fs/inodes/InodeNumber.h"
#include "eden/fs/store/ObjectFetchContext.h"

namespace folly {
class IOBuf;
} // namespace folly

namespace facebook::eden {

class EdenStats;
using EdenStatsPtr = RefPtr<EdenStats>;

/**
 * The inode-facing operation surface for FSKit mounts, shaped like FSKit's
 * FSVolume operations rather than a kernel wire protocol. The RPC channel calls
 * it on behalf of the extension's volume handlers.
 *
 * lookup takes an fs reference on the returned inode, which the extension
 * returns via reclaim() when the FSItem is reclaimed.
 */
class FSKitDispatcher {
 public:
  explicit FSKitDispatcher(EdenStatsPtr stats);
  virtual ~FSKitDispatcher();

  const EdenStatsPtr& getStats() const {
    return stats_;
  }

  virtual ImmediateFuture<struct stat> getattr(
      InodeNumber ino,
      const ObjectFetchContextPtr& context) = 0;

  struct LookupRes {
    InodeNumber ino;
    struct stat st;
    /**
     * The name as the directory stores it. On a case-insensitive mount it
     * can differ from the name that was looked up.
     */
    PathComponent name;
  };

  virtual ImmediateFuture<LookupRes> lookup(
      InodeNumber dir,
      PathComponent name,
      const ObjectFetchContextPtr& context) = 0;

  struct ReadRes {
    std::unique_ptr<folly::IOBuf> data;
    bool isEof;
  };

  virtual ImmediateFuture<ReadRes> read(
      InodeNumber ino,
      size_t size,
      FileOffset offset,
      const ObjectFetchContextPtr& context) = 0;

  struct ReaddirEntry {
    InodeNumber ino;
    std::string name;
    uint8_t type; // DT_REG, DT_DIR, etc.
  };

  struct ReaddirRes {
    std::vector<ReaddirEntry> entries;
    bool isEof;
  };

  virtual ImmediateFuture<ReaddirRes> readdir(
      InodeNumber dir,
      FileOffset offset,
      uint32_t count,
      const ObjectFetchContextPtr& context) = 0;

  /**
   * Return `count` fs references taken by lookup; called when the extension
   * reclaims the corresponding FSItem.
   */
  virtual void reclaim(InodeNumber ino, uint64_t count) = 0;

 private:
  EdenStatsPtr stats_;
};

} // namespace facebook::eden
