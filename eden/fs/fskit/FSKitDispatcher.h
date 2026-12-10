/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#pragma once

#include <sys/stat.h>
#include <memory>
#include <optional>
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
 *
 * A caller may let go of the arguments it passes by reference as soon as a
 * call returns, so an implementation copies what its continuations use.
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

  /**
   * lookup(), except that an implementation may report a missing name as
   * std::nullopt instead of an ENOENT error. Other errors are still errors.
   * The default forwards to lookup().
   */
  virtual ImmediateFuture<std::optional<LookupRes>> lookupIfExists(
      InodeNumber dir,
      PathComponent name,
      const ObjectFetchContextPtr& context);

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
   * The result of an entry-creating operation. The new child has one fs
   * refcount already taken. `parent` has the attributes of the directory,
   * read after the child was created.
   */
  struct CreateRes {
    InodeNumber ino;
    struct stat attr;
    struct stat parent;
  };

  virtual ImmediateFuture<CreateRes> create(
      InodeNumber dir,
      PathComponent name,
      mode_t mode,
      const ObjectFetchContextPtr& context) = 0;

  virtual ImmediateFuture<CreateRes> mkdir(
      InodeNumber dir,
      PathComponent name,
      mode_t mode,
      const ObjectFetchContextPtr& context) = 0;

  virtual ImmediateFuture<CreateRes> symlink(
      InodeNumber dir,
      PathComponent name,
      folly::StringPiece target,
      const ObjectFetchContextPtr& context) = 0;

  virtual ImmediateFuture<CreateRes> mknod(
      InodeNumber dir,
      PathComponent name,
      mode_t mode,
      dev_t rdev,
      const ObjectFetchContextPtr& context) = 0;

  struct RemoveRes {
    // Read before the entry was removed.
    struct stat removed;
    // Read after it.
    struct stat dir;
  };

  /**
   * unlink() and rmdir() return the attributes of the removed item and of the
   * directory. The removed item is stat'd before the removal, so a failed
   * fetch of a file's size fails the request while nothing is removed.
   */
  virtual ImmediateFuture<RemoveRes> unlink(
      InodeNumber dir,
      PathComponent name,
      const ObjectFetchContextPtr& context) = 0;

  virtual ImmediateFuture<RemoveRes> rmdir(
      InodeNumber dir,
      PathComponent name,
      const ObjectFetchContextPtr& context) = 0;

  struct RenameRes {
    struct stat moved;
    struct stat fromDir;
    struct stat toDir;
    // Set when the destination name held an item.
    std::optional<struct stat> replaced;
  };

  /**
   * Renames an entry and returns the attributes of the moved item and of both
   * directories as one operation. All three are read after the rename.
   * `replaced` has the attributes of the item under the destination name, read
   * before the rename.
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
    FileOffset cookie;
    std::optional<struct stat> attributes;
  };

  struct ReaddirRes {
    std::vector<ReaddirEntry> entries;
    uint64_t verifier;
    bool isEof;
  };

  /**
   * The bytes a readdir page may take in the caller's reply. Only the caller
   * knows how it encodes an entry, so it says what one costs: `entryBytes`
   * plus the length of the name. The first entry of a page is returned
   * whatever it costs.
   */
  struct ReaddirBudget {
    size_t bytes;
    size_t entryBytes;
  };

  /**
   * A page ends at `count` entries or before the entry that would take it
   * over `budget`, whichever comes first, and attributes are read only for
   * the entries of the page. isEof is set only when no entry is left.
   */
  virtual ImmediateFuture<ReaddirRes> readdir(
      InodeNumber dir,
      FileOffset offset,
      uint32_t count,
      ReaddirBudget budget,
      // Zero requests names and types only. Nonzero requests the fixed v1
      // attribute set without taking lookup references.
      uint64_t requestedAttributes,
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
