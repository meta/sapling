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
struct DesiredMetadata;

/**
 * The inode-facing operation surface for FSKit mounts, shaped like FSKit's
 * FSVolume operations rather than a kernel wire protocol. The RPC channel calls
 * it on behalf of the extension's volume handlers.
 *
 * lookup and the entry-creating operations take an fs reference on the
 * returned inode, which the extension returns via reclaim() when the FSItem is
 * reclaimed.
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

  virtual ImmediateFuture<struct stat> setattr(
      InodeNumber ino,
      const DesiredMetadata& metadata,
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

  virtual ImmediateFuture<std::string> readlink(
      InodeNumber ino,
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

  /**
   * Takes ownership of the buffer so wire payloads reach the inode layer
   * without an intermediate copy.
   */
  virtual ImmediateFuture<size_t> write(
      InodeNumber ino,
      std::unique_ptr<folly::IOBuf> data,
      FileOffset offset,
      const ObjectFetchContextPtr& context) = 0;

  virtual ImmediateFuture<folly::Unit> fsync(
      InodeNumber ino,
      bool datasync,
      const ObjectFetchContextPtr& context) = 0;

  /**
   * Entry-creating operations; each returns the new child with one fs
   * refcount already taken.
   */
  virtual ImmediateFuture<std::tuple<InodeNumber, struct stat>> create(
      InodeNumber dir,
      PathComponent name,
      mode_t mode,
      const ObjectFetchContextPtr& context) = 0;

  virtual ImmediateFuture<std::tuple<InodeNumber, struct stat>> mkdir(
      InodeNumber dir,
      PathComponent name,
      mode_t mode,
      const ObjectFetchContextPtr& context) = 0;

  virtual ImmediateFuture<std::tuple<InodeNumber, struct stat>> symlink(
      InodeNumber dir,
      PathComponent name,
      folly::StringPiece target,
      const ObjectFetchContextPtr& context) = 0;

  virtual ImmediateFuture<std::tuple<InodeNumber, struct stat>> mknod(
      InodeNumber dir,
      PathComponent name,
      mode_t mode,
      dev_t rdev,
      const ObjectFetchContextPtr& context) = 0;

  virtual ImmediateFuture<folly::Unit> unlink(
      InodeNumber dir,
      PathComponent name,
      const ObjectFetchContextPtr& context) = 0;

  virtual ImmediateFuture<folly::Unit> rmdir(
      InodeNumber dir,
      PathComponent name,
      const ObjectFetchContextPtr& context) = 0;

  struct RenameRes {
    struct stat moved;
    struct stat fromDir;
    struct stat toDir;
  };

  /**
   * Renames an entry and returns the attributes of the moved item and of both
   * directories as one operation. All three are read after the rename.
   *
   * The moved item is also stat'd before the rename, so a failed fetch of a
   * file's size fails the request while nothing is renamed. If its stat after
   * the rename fails, `moved` has the attributes from before the rename.
   */
  virtual ImmediateFuture<RenameRes> rename(
      InodeNumber fromDir,
      PathComponent fromName,
      InodeNumber toDir,
      PathComponent toName,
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
   * Return `count` fs references taken by lookup and the entry-creating
   * operations; called when the extension reclaims the corresponding FSItem.
   */
  virtual void reclaim(InodeNumber ino, uint64_t count) = 0;

 private:
  EdenStatsPtr stats_;
};

} // namespace facebook::eden
