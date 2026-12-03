/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#include "eden/fs/inodes/FSKitDispatcherImpl.h"

#ifdef EDEN_HAVE_FSKIT

#include <folly/futures/Future.h>
#include <folly/io/IOBuf.h>
#include <algorithm>
#include <limits>

#include "eden/fs/inodes/EdenMount.h"
#include "eden/fs/inodes/FileInode.h"
#include "eden/fs/inodes/InodeError.h"
#include "eden/fs/inodes/InodeMap.h"
#include "eden/fs/inodes/InodeMetadata.h"
#include "eden/fs/inodes/Overlay.h"
#include "eden/fs/inodes/TreeInode.h"
#include "eden/fs/telemetry/EdenStats.h"

namespace facebook::eden {

namespace {

ImmediateFuture<struct stat> statHelper(
    const InodePtr& inode,
    const ObjectFetchContextPtr& context) {
  return inode->statWithOverlayFallback(context);
}

/**
 * Stat the freshly created child and hand it back with one fs refcount
 * taken (the FUSE entry-creation contract).
 */
ImmediateFuture<std::tuple<InodeNumber, struct stat>> statNewChild(
    InodePtr child,
    const ObjectFetchContextPtr& context) {
  auto statFut = statHelper(child, context);
  return std::move(statFut).thenValue(
      [child = std::move(child)](
          struct stat st) -> std::tuple<InodeNumber, struct stat> {
        child->markGcRef();
        child->incFsRefcount();
        return {child->getNodeId(), st};
      });
}

/**
 * statNewChild() for a child that a lookup found, with the name its entry is
 * stored under.
 */
ImmediateFuture<FSKitDispatcher::LookupRes> statFoundChild(
    TreeInode::NamedChild child,
    const ObjectFetchContextPtr& context) {
  return statNewChild(std::move(child.inode), context)
      .thenValue([name = std::move(child.name)](
                     std::tuple<InodeNumber, struct stat>&& found) mutable {
        return FSKitDispatcher::LookupRes{
            std::get<0>(found), std::get<1>(found), std::move(name)};
      });
}

/**
 * Whether a remount would lose an entry created under name: unless
 * nfs:allow-apple-double is set, the overlay discards "._" (AppleDouble)
 * entries when it loads a directory.
 */
bool overlayDiscards(const EdenMount& mount, PathComponentPiece name) {
  return mount.getOverlay()->filtersAppleDouble() &&
      name.view().starts_with("._");
}

ImmediateFuture<std::tuple<InodeNumber, struct stat>> discardedName() {
  return makeImmediateFuture<std::tuple<InodeNumber, struct stat>>(
      std::system_error(EACCES, std::generic_category()));
}

} // namespace

FSKitDispatcherImpl::FSKitDispatcherImpl(EdenMount* mount)
    : FSKitDispatcher(mount->getStats().copy()),
      mount_(mount),
      inodeMap_(mount_->getInodeMap()) {}

ImmediateFuture<struct stat> FSKitDispatcherImpl::getattr(
    InodeNumber ino,
    const ObjectFetchContextPtr& context) {
  return inodeMap_->lookupInode(ino, context)
      .thenValue([context = context.copy()](const InodePtr& inode) {
        inode->markGcRef();
        return statHelper(inode, context);
      });
}

ImmediateFuture<struct stat> FSKitDispatcherImpl::setattr(
    InodeNumber ino,
    const DesiredMetadata& metadata,
    const ObjectFetchContextPtr& context) {
  return inodeMap_->lookupInode(ino, context)
      .thenValue([metadata, context = context.copy()](const InodePtr& inode) {
        return inode->setattr(metadata, context);
      });
}

ImmediateFuture<FSKitDispatcher::LookupRes> FSKitDispatcherImpl::lookup(
    InodeNumber dir,
    PathComponent name,
    const ObjectFetchContextPtr& context) {
  return inodeMap_->lookupTreeInode(dir, context)
      .thenValue([name = std::move(name),
                  context = context.copy()](TreeInodePtr&& tree) mutable {
        auto found = tree->getOrLoadNamedChildIfExists(name, context);
        return std::move(found).thenValue(
            [tree = std::move(tree),
             name = std::move(name),
             context = std::move(context)](
                std::optional<TreeInode::NamedChild>&& child)
                -> ImmediateFuture<LookupRes> {
              if (!child) {
                throw InodeError(ENOENT, tree, name);
              }
              return statFoundChild(std::move(*child), context);
            });
      });
}

ImmediateFuture<std::string> FSKitDispatcherImpl::readlink(
    InodeNumber ino,
    const ObjectFetchContextPtr& context) {
  return inodeMap_->lookupFileInode(ino, context)
      .thenValue([context = context.copy()](const FileInodePtr& inode) {
        inode->markGcRef();
        return inode->readlink(context);
      });
}

ImmediateFuture<FSKitDispatcher::ReadRes> FSKitDispatcherImpl::read(
    InodeNumber ino,
    size_t size,
    FileOffset offset,
    const ObjectFetchContextPtr& context) {
  return inodeMap_->lookupFileInode(ino, context)
      .thenValue(
          [context = context.copy(), size, offset](const FileInodePtr& inode) {
            inode->markGcRef();
            return inode->read(size, offset, context)
                .thenValue(
                    [](std::tuple<std::unique_ptr<folly::IOBuf>, bool>&& res) {
                      auto [data, isEof] = std::move(res);
                      return ReadRes{std::move(data), isEof};
                    });
          });
}

ImmediateFuture<size_t> FSKitDispatcherImpl::write(
    InodeNumber ino,
    std::unique_ptr<folly::IOBuf> data,
    FileOffset offset,
    const ObjectFetchContextPtr& context) {
  return inodeMap_->lookupFileInode(ino, context)
      .thenValue([data = std::move(data), offset, context = context.copy()](
                     FileInodePtr&& inode) mutable {
        return inode->write(std::move(data), offset, context);
      });
}

ImmediateFuture<folly::Unit> FSKitDispatcherImpl::fsync(
    InodeNumber ino,
    bool datasync,
    const ObjectFetchContextPtr& context) {
  return inodeMap_->lookupFileInode(ino, context)
      .thenValue(
          [datasync](FileInodePtr inode) { return inode->fsync(datasync); });
}

ImmediateFuture<std::tuple<InodeNumber, struct stat>>
FSKitDispatcherImpl::create(
    InodeNumber dir,
    PathComponent name,
    mode_t mode,
    const ObjectFetchContextPtr& context) {
  return mknod(dir, std::move(name), S_IFREG | (0777 & mode), 0, context);
}

ImmediateFuture<std::tuple<InodeNumber, struct stat>>
FSKitDispatcherImpl::mkdir(
    InodeNumber dir,
    PathComponent name,
    mode_t mode,
    const ObjectFetchContextPtr& context) {
  if (overlayDiscards(*mount_, name)) {
    return discardedName();
  }
  return inodeMap_->lookupTreeInode(dir, context)
      .thenValue([childName = std::move(name), mode, context = context.copy()](
                     const TreeInodePtr& inode) {
        auto child = inode->mkdir(childName, mode, InvalidationRequired::No);
        return statNewChild(child, context);
      });
}

ImmediateFuture<std::tuple<InodeNumber, struct stat>>
FSKitDispatcherImpl::symlink(
    InodeNumber dir,
    PathComponent name,
    folly::StringPiece target,
    const ObjectFetchContextPtr& context) {
  if (overlayDiscards(*mount_, name)) {
    return discardedName();
  }
  return inodeMap_->lookupTreeInode(dir, context)
      .thenValue([childName = std::move(name),
                  linkContents = target.str(),
                  context = context.copy()](const TreeInodePtr& inode) {
        auto child =
            inode->symlink(childName, linkContents, InvalidationRequired::No);
        return statNewChild(child, context);
      });
}

ImmediateFuture<std::tuple<InodeNumber, struct stat>>
FSKitDispatcherImpl::mknod(
    InodeNumber dir,
    PathComponent name,
    mode_t mode,
    dev_t rdev,
    const ObjectFetchContextPtr& context) {
  if (overlayDiscards(*mount_, name)) {
    return discardedName();
  }
  return inodeMap_->lookupTreeInode(dir, context)
      .thenValue(
          [childName = std::move(name), mode, rdev, context = context.copy()](
              const TreeInodePtr& inode) {
            auto child =
                inode->mknod(childName, mode, rdev, InvalidationRequired::No);
            return statNewChild(child, context);
          });
}

ImmediateFuture<folly::Unit> FSKitDispatcherImpl::unlink(
    InodeNumber dir,
    PathComponent name,
    const ObjectFetchContextPtr& context) {
  return inodeMap_->lookupTreeInode(dir, context)
      .thenValue([childName = std::move(name),
                  context = context.copy()](const TreeInodePtr& inode) {
        return inode->unlink(childName, InvalidationRequired::No, context);
      });
}

ImmediateFuture<folly::Unit> FSKitDispatcherImpl::rmdir(
    InodeNumber dir,
    PathComponent name,
    const ObjectFetchContextPtr& context) {
  return inodeMap_->lookupTreeInode(dir, context)
      .thenValue([childName = std::move(name),
                  context = context.copy()](const TreeInodePtr& inode) {
        return inode->rmdir(childName, InvalidationRequired::No, context);
      });
}

ImmediateFuture<FSKitDispatcher::ReaddirRes> FSKitDispatcherImpl::readdir(
    InodeNumber dir,
    FileOffset offset,
    uint32_t count,
    const ObjectFetchContextPtr& context) {
  if (count == 0) {
    // A page with no room is empty without being the end of the listing, so a
    // caller that reads until the end would never finish.
    return makeImmediateFuture<ReaddirRes>(
        std::system_error(EINVAL, std::generic_category()));
  }
  return inodeMap_->lookupTreeInode(dir, context)
      .thenValue([context = context.copy()](TreeInodePtr&& inode) {
        auto prepared = inode->fskitPrepareReaddir(context);
        return std::move(prepared).thenValue(
            [inode = std::move(inode)](folly::Unit&&) mutable {
              return std::move(inode);
            });
      })
      .thenValue([offset, count](const TreeInodePtr& inode) {
        inode->markGcRef();
        // Offset scheme (matching readdirImpl):
        //   0: start at the beginning
        //   1: start after .
        //   2: start after ..
        //   2+N: start after inode N
        std::vector<ReaddirEntry> entries;
        const bool isEof = inode->fskitReaddir(
            offset,
            [&entries, count](
                folly::StringPiece name, const DirEntry& entry, uint64_t) {
              if (entries.size() >= count) {
                return false;
              }
              entries.push_back(
                  ReaddirEntry{
                      entry.getInodeNumber(),
                      name.str(),
                      static_cast<uint8_t>(entry.getDtype())});
              return true;
            });
        return ReaddirRes{std::move(entries), isEof};
      });
}

void FSKitDispatcherImpl::reclaim(InodeNumber ino, uint64_t count) {
  const auto clamped = static_cast<uint32_t>(
      std::min<uint64_t>(count, std::numeric_limits<uint32_t>::max()));
  inodeMap_->decFsRefcount(ino, clamped);
}

} // namespace facebook::eden

#endif
