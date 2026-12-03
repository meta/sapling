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
#include <folly/logging/xlog.h>
#include <algorithm>
#include <limits>
#include <utility>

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

void statDirs(
    const TreeInodePtr& fromTree,
    const TreeInodePtr& toTree,
    FSKitDispatcher::RenameRes& result,
    const ObjectFetchContextPtr& context) {
  fromTree->markGcRef();
  result.fromDir = fromTree->statAfterMutation(*context);
  if (fromTree == toTree) {
    result.toDir = result.fromDir;
    return;
  }
  toTree->markGcRef();
  result.toDir = toTree->statAfterMutation(*context);
}

/**
 * The result of a rename that happened. The moved item is stat'd again, so
 * `moved` includes a write that completed while the rename ran. That stat
 * must not fail the request now, so `movedBefore`, the stat from before the
 * rename, replaces it when it fails.
 */
ImmediateFuture<FSKitDispatcher::RenameRes> statRenamed(
    InodePtr source,
    const struct stat& movedBefore,
    TreeInodePtr fromTree,
    TreeInodePtr toTree,
    const ObjectFetchContextPtr& context) {
  auto movedAfter = statHelper(source, context);
  return std::move(movedAfter)
      .thenTry([source = std::move(source),
                movedBefore,
                fromTree = std::move(fromTree),
                toTree = std::move(toTree),
                context = context.copy()](folly::Try<struct stat>&& moved) {
        FSKitDispatcher::RenameRes result{};
        if (moved.hasValue()) {
          result.moved = moved.value();
        } else {
          XLOGF(
              WARN,
              "error getting attributes for inode {} ({}) after renaming it: {}",
              source->getNodeId(),
              source->getLogPath(),
              moved.exception().what());
          result.moved = movedBefore;
        }
        statDirs(fromTree, toTree, result, context);
        return result;
      });
}

/**
 * rename() once both directories are loaded. The moved item stays referenced
 * until the result is built, so its inode still holds its size for the stat
 * after the rename.
 */
ImmediateFuture<FSKitDispatcher::RenameRes> renameChild(
    TreeInodePtr fromTree,
    TreeInodePtr toTree,
    PathComponent fromName,
    PathComponent toName,
    const ObjectFetchContextPtr& context) {
  auto sourceFuture = fromTree->getOrLoadChild(fromName, context);
  return std::move(sourceFuture)
      .thenValue([context = context.copy()](InodePtr&& source) {
        source->markGcRef();
        // Fetches the moved file's size if its inode does not hold it. A
        // failed fetch fails the request here, while nothing is renamed.
        auto movedBefore = statHelper(source, context);
        return std::move(movedBefore)
            .thenValue([source = std::move(source)](struct stat&& st) mutable {
              return std::pair{std::move(source), st};
            });
      })
      .thenValue([fromTree = std::move(fromTree),
                  toTree = std::move(toTree),
                  fromName = std::move(fromName),
                  toName = std::move(toName),
                  context = context.copy()](
                     std::pair<InodePtr, struct stat>&& moved) mutable {
        auto renamed = fromTree->rename(
            fromName, toTree, toName, InvalidationRequired::No, context);
        return std::move(renamed).thenValue(
            [fromTree = std::move(fromTree),
             toTree = std::move(toTree),
             moved = std::move(moved),
             context = context.copy()](folly::Unit&&) mutable {
              return statRenamed(
                  std::move(moved.first),
                  moved.second,
                  std::move(fromTree),
                  std::move(toTree),
                  context);
            });
      });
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

ImmediateFuture<FSKitDispatcher::RenameRes> FSKitDispatcherImpl::rename(
    InodeNumber fromDir,
    PathComponent fromName,
    InodeNumber toDir,
    PathComponent toName,
    const ObjectFetchContextPtr& context) {
  if (overlayDiscards(*mount_, toName)) {
    return makeImmediateFuture<RenameRes>(
        std::system_error(EACCES, std::generic_category()));
  }
  auto fromFuture = inodeMap_->lookupTreeInode(fromDir, context);
  auto toFuture = fromDir == toDir
      ? ImmediateFuture<TreeInodePtr>{TreeInodePtr{}}
      : inodeMap_->lookupTreeInode(toDir, context);
  return std::move(fromFuture)
      .thenValue([toFuture = std::move(toFuture),
                  fromName = std::move(fromName),
                  toName = std::move(toName),
                  context = context.copy()](TreeInodePtr&& fromTree) mutable {
        return std::move(toFuture).thenValue(
            [fromTree = std::move(fromTree),
             fromName = std::move(fromName),
             toName = std::move(toName),
             context = context.copy()](TreeInodePtr&& toTree) mutable {
              if (!toTree) {
                toTree = fromTree;
              }
              return renameChild(
                  std::move(fromTree),
                  std::move(toTree),
                  std::move(fromName),
                  std::move(toName),
                  context);
            });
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
