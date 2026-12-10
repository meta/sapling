/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#pragma once

#include "eden/fs/eden-config.h"

#ifdef EDEN_HAVE_FSKIT

#include "eden/fs/fskit/FSKitDispatcher.h"

namespace facebook::eden {

class EdenMount;
class InodeMap;

class FSKitDispatcherImpl final : public FSKitDispatcher {
 public:
  explicit FSKitDispatcherImpl(EdenMount* mount);

  ImmediateFuture<struct stat> getattr(
      InodeNumber ino,
      const ObjectFetchContextPtr& context) override;

  ImmediateFuture<struct stat> setattr(
      InodeNumber ino,
      const DesiredMetadata& metadata,
      const ObjectFetchContextPtr& context) override;

  ImmediateFuture<LookupRes> lookup(
      InodeNumber dir,
      PathComponent name,
      const ObjectFetchContextPtr& context) override;

  ImmediateFuture<std::optional<LookupRes>> lookupIfExists(
      InodeNumber dir,
      PathComponent name,
      const ObjectFetchContextPtr& context) override;

  ImmediateFuture<std::string> readlink(
      InodeNumber ino,
      const ObjectFetchContextPtr& context) override;

  ImmediateFuture<ReadRes> read(
      InodeNumber ino,
      size_t size,
      FileOffset offset,
      const ObjectFetchContextPtr& context) override;

  ImmediateFuture<size_t> write(
      InodeNumber ino,
      std::unique_ptr<folly::IOBuf> data,
      FileOffset offset,
      const ObjectFetchContextPtr& context) override;

  ImmediateFuture<folly::Unit> fsync(
      InodeNumber ino,
      bool datasync,
      const ObjectFetchContextPtr& context) override;

  ImmediateFuture<CreateRes> create(
      InodeNumber dir,
      PathComponent name,
      mode_t mode,
      const ObjectFetchContextPtr& context) override;

  ImmediateFuture<CreateRes> mkdir(
      InodeNumber dir,
      PathComponent name,
      mode_t mode,
      const ObjectFetchContextPtr& context) override;

  ImmediateFuture<CreateRes> symlink(
      InodeNumber dir,
      PathComponent name,
      folly::StringPiece target,
      const ObjectFetchContextPtr& context) override;

  ImmediateFuture<CreateRes> mknod(
      InodeNumber dir,
      PathComponent name,
      mode_t mode,
      dev_t rdev,
      const ObjectFetchContextPtr& context) override;

  ImmediateFuture<RemoveRes> unlink(
      InodeNumber dir,
      PathComponent name,
      const ObjectFetchContextPtr& context) override;

  ImmediateFuture<RemoveRes> rmdir(
      InodeNumber dir,
      PathComponent name,
      const ObjectFetchContextPtr& context) override;

  ImmediateFuture<RenameRes> rename(
      InodeNumber fromDir,
      PathComponent fromName,
      InodeNumber toDir,
      PathComponent toName,
      const ObjectFetchContextPtr& context) override;

  ImmediateFuture<ReaddirRes> readdir(
      InodeNumber dir,
      FileOffset offset,
      uint32_t count,
      ReaddirBudget budget,
      uint64_t requestedAttributes,
      const ObjectFetchContextPtr& context) override;

  void reclaim(InodeNumber ino, uint64_t count) override;

 private:
  // The EdenMount owns this dispatcher (via its FSKit channel), so the raw
  // pointer is always valid.
  EdenMount* const mount_;
  InodeMap* const inodeMap_;
};

} // namespace facebook::eden

#endif
