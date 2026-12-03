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

  ImmediateFuture<LookupRes> lookup(
      InodeNumber dir,
      PathComponent name,
      const ObjectFetchContextPtr& context) override;

  ImmediateFuture<ReadRes> read(
      InodeNumber ino,
      size_t size,
      FileOffset offset,
      const ObjectFetchContextPtr& context) override;

  ImmediateFuture<ReaddirRes> readdir(
      InodeNumber dir,
      FileOffset offset,
      uint32_t count,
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
