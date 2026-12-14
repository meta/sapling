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
    const std::optional<struct stat>& replaced,
    TreeInodePtr fromTree,
    TreeInodePtr toTree,
    const ObjectFetchContextPtr& context) {
  auto movedAfter = statHelper(source, context);
  return std::move(movedAfter)
      .thenTry([source = std::move(source),
                movedBefore,
                replaced,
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
        result.replaced = replaced;
        statDirs(fromTree, toTree, result, context);
        return result;
      });
}

/**
 * The attributes of the item that a rename of `moved` to `name` replaces, or
 * nullopt when it replaces none. A rename that only changes the case of a
 * name on a case-insensitive mount finds the moved item under `name`.
 */
ImmediateFuture<std::optional<struct stat>> statReplacedChild(
    const TreeInodePtr& tree,
    PathComponentPiece name,
    InodeNumber moved,
    const ObjectFetchContextPtr& context) {
  return tree->getOrLoadChildIfExists(name, context)
      .thenValue(
          [moved, context = context.copy()](
              InodePtr&& child) -> ImmediateFuture<std::optional<struct stat>> {
            if (!child || child->getNodeId() == moved) {
              return std::optional<struct stat>{};
            }
            auto attributes = statHelper(child, context);
            return std::move(attributes)
                .thenValue([](struct stat&& st) -> std::optional<struct stat> {
                  return st;
                });
          });
}

struct RenameStats {
  InodePtr source;
  struct stat moved;
  std::optional<struct stat> replaced;
};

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
      .thenValue([toTree, toName, context = context.copy()](
                     std::pair<InodePtr, struct stat>&& moved) mutable {
        // Like the stat of the moved item, a failed fetch of the replaced
        // file's size fails the request while nothing is renamed.
        auto replaced = statReplacedChild(
            toTree, toName, moved.first->getNodeId(), context);
        return std::move(replaced).thenValue(
            [moved = std::move(moved)](
                std::optional<struct stat>&& replaced) mutable {
              return RenameStats{
                  std::move(moved.first), moved.second, std::move(replaced)};
            });
      })
      .thenValue([fromTree = std::move(fromTree),
                  toTree = std::move(toTree),
                  fromName = std::move(fromName),
                  toName = std::move(toName),
                  context = context.copy()](RenameStats&& stats) mutable {
        auto renamed = fromTree->rename(
            fromName, toTree, toName, InvalidationRequired::No, context);
        return std::move(renamed).thenValue(
            [fromTree = std::move(fromTree),
             toTree = std::move(toTree),
             stats = std::move(stats),
             context = context.copy()](folly::Unit&&) mutable {
              return statRenamed(
                  std::move(stats.source),
                  stats.moved,
                  stats.replaced,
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

/**
 * Whether name in dir is the directory that fseventsd makes at the root of a
 * local volume for its event log. In a checkout it would be an untracked
 * directory. fseventsd delivers events without it.
 */
bool isFseventsdLog(InodeNumber dir, PathComponentPiece name) {
  return dir == kRootNodeId && name.view() == ".fseventsd";
}

ImmediateFuture<FSKitDispatcher::CreateRes> discardedName() {
  return makeImmediateFuture<FSKitDispatcher::CreateRes>(
      std::system_error(EACCES, std::generic_category()));
}

/**
 * The result of an entry-creating operation: `child`, the new entry with one
 * fs refcount taken, and the attributes of `parent` read after the child was
 * created. The parent's stat starts no fetch or permission recheck, whose
 * failure would fail a create that already happened.
 */
ImmediateFuture<FSKitDispatcher::CreateRes> statCreated(
    TreeInodePtr parent,
    ImmediateFuture<std::tuple<InodeNumber, struct stat>> child,
    const ObjectFetchContextPtr& context) {
  return std::move(child).thenValue(
      [parent = std::move(parent),
       context = context.copy()](std::tuple<InodeNumber, struct stat>&& entry) {
        parent->markGcRef();
        return FSKitDispatcher::CreateRes{
            std::get<0>(entry),
            std::get<1>(entry),
            parent->statAfterMutation(*context)};
      });
}

/**
 * The attributes of `dir` once `removed`, the removal of one of its entries,
 * has completed.
 */
/**
 * unlink() or rmdir() once the directory is loaded.
 */
ImmediateFuture<FSKitDispatcher::RemoveRes> removeChild(
    TreeInodePtr dir,
    PathComponent name,
    bool directory,
    const ObjectFetchContextPtr& context) {
  auto childFuture = dir->getOrLoadChild(name, context);
  return std::move(childFuture)
      .thenValue([context = context.copy()](InodePtr&& child) {
        // Fetches the removed file's size if its inode does not hold it. A
        // failed fetch fails the request here, while nothing is removed.
        return statHelper(child, context);
      })
      .thenValue([dir = std::move(dir),
                  name = std::move(name),
                  directory,
                  context = context.copy()](struct stat&& removed) mutable {
        auto removal = directory
            ? dir->rmdir(name, InvalidationRequired::No, context)
            : dir->unlink(name, InvalidationRequired::No, context);
        return std::move(removal).thenValue(
            [dir = std::move(dir), removed, context = context.copy()](
                folly::Unit&&) {
              dir->markGcRef();
              return FSKitDispatcher::RemoveRes{
                  removed, dir->statAfterMutation(*context)};
            });
      });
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

ImmediateFuture<std::optional<FSKitDispatcher::LookupRes>>
FSKitDispatcherImpl::lookupIfExists(
    InodeNumber dir,
    PathComponent name,
    const ObjectFetchContextPtr& context) {
  return inodeMap_->lookupTreeInode(dir, context)
      .thenValue([name = std::move(name),
                  context = context.copy()](const TreeInodePtr& inode) mutable {
        auto childFut = inode->getOrLoadNamedChildIfExists(name, context);
        return std::move(childFut).thenValue(
            [context = std::move(context)](
                std::optional<TreeInode::NamedChild>&& child)
                -> ImmediateFuture<std::optional<LookupRes>> {
              if (!child) {
                return std::optional<LookupRes>{};
              }
              return statFoundChild(std::move(*child), context)
                  .thenValue([](LookupRes&& found) {
                    return std::optional<LookupRes>{std::move(found)};
                  });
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

ImmediateFuture<FSKitDispatcher::CreateRes> FSKitDispatcherImpl::create(
    InodeNumber dir,
    PathComponent name,
    mode_t mode,
    const ObjectFetchContextPtr& context) {
  return mknod(dir, std::move(name), S_IFREG | (0777 & mode), 0, context);
}

ImmediateFuture<FSKitDispatcher::CreateRes> FSKitDispatcherImpl::mkdir(
    InodeNumber dir,
    PathComponent name,
    mode_t mode,
    const ObjectFetchContextPtr& context) {
  if (overlayDiscards(*mount_, name) || isFseventsdLog(dir, name)) {
    return discardedName();
  }
  return inodeMap_->lookupTreeInode(dir, context)
      .thenValue([childName = std::move(name), mode, context = context.copy()](
                     const TreeInodePtr& inode) {
        auto child = inode->mkdir(childName, mode, InvalidationRequired::No);
        child->markGcRef();
        child->incFsRefcount();
        // statNewChild() can start a permission recheck of the directory.
        return statCreated(
            inode,
            std::tuple{child->getNodeId(), child->statNewlyCreated(*context)},
            context);
      });
}

ImmediateFuture<FSKitDispatcher::CreateRes> FSKitDispatcherImpl::symlink(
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
        return statCreated(inode, statNewChild(child, context), context);
      });
}

ImmediateFuture<FSKitDispatcher::CreateRes> FSKitDispatcherImpl::mknod(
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
            return statCreated(inode, statNewChild(child, context), context);
          });
}

ImmediateFuture<FSKitDispatcher::RemoveRes> FSKitDispatcherImpl::unlink(
    InodeNumber dir,
    PathComponent name,
    const ObjectFetchContextPtr& context) {
  return inodeMap_->lookupTreeInode(dir, context)
      .thenValue([name = std::move(name),
                  context = context.copy()](TreeInodePtr&& inode) mutable {
        return removeChild(
            std::move(inode), std::move(name), /*directory=*/false, context);
      });
}

ImmediateFuture<FSKitDispatcher::RemoveRes> FSKitDispatcherImpl::rmdir(
    InodeNumber dir,
    PathComponent name,
    const ObjectFetchContextPtr& context) {
  return inodeMap_->lookupTreeInode(dir, context)
      .thenValue([name = std::move(name),
                  context = context.copy()](TreeInodePtr&& inode) mutable {
        return removeChild(
            std::move(inode), std::move(name), /*directory=*/true, context);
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
    ReaddirBudget budget,
    uint64_t requestedAttributes,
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
      .thenValue([offset,
                  count,
                  budget,
                  requestedAttributes,
                  context = context.copy()](const TreeInodePtr& inode) {
        inode->markGcRef();
        // Offset scheme (matching readdirImpl):
        //   0: start at the beginning
        //   1: start after .
        //   2: start after ..
        //   2+N: start after inode N
        std::vector<ReaddirEntry> entries;
        // With attributes: one element per entry, the inode of a child that
        // was loaded when it was listed, null otherwise.
        std::vector<InodePtr> loaded;
        const bool wantAttributes = requestedAttributes != 0;
        // Room for a whole page, so that the entries are not moved while the
        // page grows. `count` is the caller's, so no more than this is
        // reserved.
        constexpr size_t kReservedEntries = 256;
        entries.reserve(std::min<size_t>(count, kReservedEntries));
        if (wantAttributes) {
          loaded.reserve(std::min<size_t>(count, kReservedEntries));
        }
        size_t usedBytes = 0;
        const bool isEof = inode->fskitReaddir(
            offset,
            [&entries, &loaded, &usedBytes, count, budget, wantAttributes](
                folly::StringPiece name,
                const DirEntry& entry,
                uint64_t cookie) {
              const auto entryBytes = budget.entryBytes + name.size();
              if (entries.size() >= count ||
                  (!entries.empty() && usedBytes + entryBytes > budget.bytes)) {
                return false;
              }
              usedBytes += entryBytes;
              entries.push_back(
                  ReaddirEntry{
                      entry.getInodeNumber(),
                      name.str(),
                      static_cast<uint8_t>(entry.getDtype()),
                      static_cast<FileOffset>(cookie),
                      std::nullopt});
              if (wantAttributes) {
                // fskitReaddir holds the contents lock for every entry that
                // has an inode, which is what makes its pointer safe to take.
                //
                // TODO: measure taking the stat of a loaded file here, under
                // the listing's contents lock, with
                // FileInode::tryGetCachedStat(). In process it cut the
                // instructions of a loaded entry by a further 8 to 10 percent.
                // It takes each file's state lock while the directory's
                // contents lock is held, so a slow write to one file can hold
                // up changes to the directory, and the access to the file is
                // no longer logged. It has not been measured under concurrent
                // load.
                loaded.push_back(entry.getInodePtr());
              }
              return true;
            });
        ReaddirRes result{std::move(entries), 1, isEof};
        if (!wantAttributes) {
          return ImmediateFuture<ReaddirRes>{std::move(result)};
        }

        const auto setAttributes = [](ReaddirEntry& entry,
                                      folly::Try<struct stat> attributes) {
          if (attributes.hasValue()) {
            entry.attributes = std::move(attributes).value();
          } else {
            XLOG_EVERY_MS(WARN, 60000)
                << "FSKit readdir failed to resolve attributes: "
                << attributes.exception().what();
          }
        };
        // "." has the cookie 1 and ".." the cookie 2. Every other entry has
        // the cookie of its inode number plus 2.
        const auto isDotEntry = [](const ReaddirEntry& entry) {
          return entry.cookie <= 2;
        };

        // The children that were not loaded when they were listed are loaded
        // together, with one acquisition of the directory's contents lock.
        std::vector<ImmediateFuture<InodePtr>> batch;
        {
          std::vector<std::pair<PathComponentPiece, InodeNumber>> wanted;
          for (size_t i = 0; i < result.entries.size(); ++i) {
            const auto& entry = result.entries[i];
            if (!loaded[i] && !isDotEntry(entry)) {
              // The name came out of the directory, so it is a valid component.
              wanted.emplace_back(
                  PathComponentPiece{entry.name, detail::SkipPathSanityCheck{}},
                  entry.ino);
            }
          }
          if (!wanted.empty()) {
            batch = inode->fskitLoadChildren(wanted, context);
          }
        }

        // These transient InodePtrs are only used for stat; unlike lookup(),
        // they do not create references for the FSKit client.
        std::vector<ImmediateFuture<folly::Unit>> attributeFutures;
        size_t nextInBatch = 0;
        for (size_t i = 0; i < result.entries.size(); ++i) {
          auto& entry = result.entries[i];
          if (isDotEntry(entry)) {
            continue;
          }
          // A child that was loaded when it was listed is stat'd through the
          // inode the listing saw, whatever its name refers to by now.
          auto attributes = loaded[i]
              ? statHelper(loaded[i], context)
              : std::move(batch[nextInBatch++])
                    .thenValue(
                        [context = context.copy()](const InodePtr& child) {
                          return statHelper(child, context);
                        });
          if (attributes.isReady()) {
            setAttributes(entry, std::move(attributes).getTry());
            continue;
          }
          attributeFutures.push_back(
              std::move(attributes)
                  .thenTry([&entry,
                            setAttributes](folly::Try<struct stat> attributes) {
                    setAttributes(entry, std::move(attributes));
                    return folly::unit;
                  }));
        }
        if (attributeFutures.empty()) {
          return ImmediateFuture<ReaddirRes>{std::move(result)};
        }
        return collectAllSafe(std::move(attributeFutures))
            .thenValue([result = std::move(result)](
                           std::vector<folly::Unit>&&) mutable {
              return std::move(result);
            });
      });
}

void FSKitDispatcherImpl::reclaim(InodeNumber ino, uint64_t count) {
  const auto clamped = static_cast<uint32_t>(
      std::min<uint64_t>(count, std::numeric_limits<uint32_t>::max()));
  inodeMap_->decFsRefcount(ino, clamped);
}

} // namespace facebook::eden

#endif
